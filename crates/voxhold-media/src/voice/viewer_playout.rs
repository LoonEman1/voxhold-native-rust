//! Stereo 48 kHz software playout for the single stream-viewer audio track.
//!
//! Decoded frames arrive from `NativeAudioStream` at 48 kHz stereo (960 i16
//! samples per 10 ms block), pass through a 5 ms linear gain ramp and a linked
//! stereo peak limiter that preserves L/R panning balance above 100%, and are
//! written to a `WinOut::open_channels(index, 48_000, 2)` sink paced by
//! `WakeSignal`.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
    time::{Duration, Instant},
};

use libwebrtc::{
    audio_stream::native::{NativeAudioStream, NativeAudioStreamOptions},
    audio_track::RtcAudioTrack,
    media_stream_track::RtcTrackState,
};
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;

use super::{
    Events, Session,
    platform::AdmPlayout,
    winmm_out::{
        ChosenOutput, OutputDevice, Sink, SwitchFailure, WAVE_MAPPER, WakeSignal, WinOut,
        choose_output, output_devices, resolve_output,
    },
};
use crate::{
    Event,
    viewer_audio::{StreamAudioConfig, ViewerAudioMode, ViewerAudioSlot},
};

mod dsp;
pub(crate) use dsp::VIEWER_BLOCK_SAMPLES;
#[cfg(test)]
pub(crate) use dsp::{RAMP_FRAMES, VIEWER_BLOCK_FRAMES, VIEWER_LIMIT_CEILING};
use dsp::{ViewerDsp, ViewerOwner};

/// Viewer playout sample rate (48 kHz).
pub(crate) const VIEWER_SAMPLE_RATE: u32 = 48_000;
/// Viewer playout channel count (stereo).
pub(crate) const VIEWER_CHANNELS: u16 = 2;
/// Bounded `NativeAudioStream` queue depth in 10 ms frames.
pub(crate) const VIEWER_QUEUE_FRAMES: usize = 8;
const IDLE_WAIT: Duration = Duration::from_millis(10);
const BLOCKED_WAIT: Duration = Duration::from_millis(50);
const STALL_TIMEOUT: Duration = Duration::from_millis(1500);
const TRACK_STATE_POLL: Duration = Duration::from_secs(1);

pub(crate) type OpenStereoSink =
    Box<dyn Fn(u32, u32, u16) -> Result<Box<dyn Sink>, String> + Send + Sync>;
pub(super) type DeviceList = dyn Fn() -> Vec<OutputDevice> + Send + Sync;

pub(crate) fn default_open_stereo(
    index: u32,
    rate: u32,
    channels: u16,
) -> Result<Box<dyn Sink>, String> {
    Ok(Box::new(WinOut::open_channels(index, rate, channels)?))
}

enum Msg {
    Frame(Vec<i16>),
}

#[derive(Default)]
struct ViewerMetrics {
    running: AtomicBool,
    dropped: AtomicU64,
    written_blocks: AtomicU64,
}

/// Cheap handle used by the remote audio receiver task to feed decoded stereo
/// frames into `ViewerPlayout`.
#[derive(Clone)]
pub(crate) struct ViewerPlayoutClip {
    sender: SyncSender<Msg>,
    metrics: Arc<ViewerMetrics>,
    owner: ViewerOwner,
    wake: Arc<WakeSignal>,
}

impl ViewerPlayoutClip {
    pub(crate) fn push_frame(&self, block: Vec<i16>) -> bool {
        if !self.owner.is_active() {
            return false;
        }
        match self.sender.try_send(Msg::Frame(block)) {
            Ok(()) => {
                self.wake.signal();
                true
            }
            Err(TrySendError::Full(_)) => {
                self.metrics.dropped.fetch_add(1, Ordering::Relaxed);
                self.wake.signal();
                true
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    pub(crate) fn attach(
        &self,
        track: RtcAudioTrack,
        runtime: tokio::runtime::Handle,
    ) -> JoinHandle<()> {
        let clip = self.clone();
        runtime.spawn(async move {
            let state = track.clone();
            let mut stream = NativeAudioStream::with_options(
                track,
                VIEWER_SAMPLE_RATE as i32,
                VIEWER_CHANNELS as i32,
                NativeAudioStreamOptions {
                    queue_size_frames: Some(VIEWER_QUEUE_FRAMES),
                },
            );
            let mut poll = tokio::time::interval(TRACK_STATE_POLL);
            poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    frame = stream.next() => match frame {
                        Some(frame) => {
                            if !clip.push_frame(frame.data.into_owned()) {
                                break;
                            }
                        }
                        None => break,
                    },
                    _ = poll.tick() => {
                        if state.state() == RtcTrackState::Ended {
                            break;
                        }
                    }
                }
            }
            stream.close();
        })
    }
}

/// Dedicated 48 kHz stereo software playout for the stream viewer.
pub(crate) struct ViewerPlayout {
    sink_slot: Arc<Mutex<Option<Box<dyn Sink>>>>,
    clip: ViewerPlayoutClip,
    metrics: Arc<ViewerMetrics>,
    open: Arc<OpenStereoSink>,
    devices: Arc<DeviceList>,
    owner: ViewerOwner,
    stop: Arc<AtomicBool>,
    wake: Arc<WakeSignal>,
    thread: Option<std::thread::JoinHandle<()>>,
    sink_gen: u64,
    applied: Option<String>,
    selection_error: Option<&'static str>,
}

impl ViewerPlayout {
    pub(crate) fn start_with(
        device: Option<&str>,
        audio: ViewerAudioSlot,
        open: Arc<OpenStereoSink>,
    ) -> Result<Self, String> {
        Self::start_with_list(device, audio, Arc::new(output_devices), open, false)
    }

    pub(crate) fn start_strict_with(
        device: Option<&str>,
        audio: ViewerAudioSlot,
        open: Arc<OpenStereoSink>,
    ) -> Result<Self, String> {
        Self::start_with_list(device, audio, Arc::new(output_devices), open, true)
    }

    #[cfg(test)]
    pub(crate) fn start_with_devices(
        device: Option<&str>,
        audio: ViewerAudioSlot,
        devices: Arc<DeviceList>,
        open: Arc<OpenStereoSink>,
        strict: bool,
    ) -> Result<Self, String> {
        Self::start_with_list(device, audio, devices, open, strict)
    }

    fn start_with_list(
        device: Option<&str>,
        audio: ViewerAudioSlot,
        devices: Arc<DeviceList>,
        open: Arc<OpenStereoSink>,
        strict: bool,
    ) -> Result<Self, String> {
        let (chosen, selection_error) = match choose_output(device, &devices()) {
            Ok(chosen) => (chosen, None),
            Err(reason) if !strict => (
                ChosenOutput {
                    index: WAVE_MAPPER,
                    applied: None,
                },
                Some(reason),
            ),
            Err(reason) => return Err(reason.to_owned()),
        };
        let sink = open(chosen.index, VIEWER_SAMPLE_RATE, VIEWER_CHANNELS)?;
        let (sender, receiver) = sync_channel(VIEWER_QUEUE_FRAMES * 2);
        let metrics = Arc::new(ViewerMetrics::default());
        metrics.running.store(true, Ordering::Release);
        let owner = ViewerOwner::new();
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(WakeSignal::new());
        let worker_metrics = metrics.clone();
        let worker_owner = owner.clone();
        let worker_stop = stop.clone();
        let worker_wake = wake.clone();
        let sink_slot: Arc<Mutex<Option<Box<dyn Sink>>>> = Arc::new(Mutex::new(None));
        let worker_sink_slot = sink_slot.clone();
        let thread = std::thread::Builder::new()
            .name("voxhold-viewer-playout".into())
            .spawn(move || {
                run(
                    sink,
                    receiver,
                    worker_sink_slot,
                    audio,
                    worker_metrics,
                    worker_stop,
                    worker_owner,
                    worker_wake,
                )
            })
            .map_err(|error| format!("Не удалось запустить вывод звука трансляции: {error}"))?;
        let clip = ViewerPlayoutClip {
            sender,
            metrics: metrics.clone(),
            owner: owner.clone(),
            wake: wake.clone(),
        };
        Ok(Self {
            sink_slot,
            clip,
            metrics,
            open,
            devices,
            owner,
            stop,
            wake,
            thread: Some(thread),
            sink_gen: 1,
            applied: chosen.applied,
            selection_error,
        })
    }

    pub(crate) fn applied(&self) -> Option<String> {
        self.applied.clone()
    }

    pub(crate) fn selection_error(&self) -> Option<&'static str> {
        self.selection_error
    }

    pub(crate) fn clip(&self) -> ViewerPlayoutClip {
        self.clip.clone()
    }

    pub(crate) fn running(&self) -> bool {
        self.metrics.running.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn written_blocks(&self) -> u64 {
        self.metrics.written_blocks.load(Ordering::Acquire)
    }

    /// Wake the playout thread immediately after a `ViewerAudioSlot` update.
    pub(crate) fn wake_config(&self) {
        self.wake.signal();
    }

    /// Switch to another stereo WinMM endpoint without disturbing the peer.
    pub(crate) fn switch_sink(
        &mut self,
        device: Option<&str>,
    ) -> Result<Option<String>, SwitchFailure> {
        let chosen = choose_output(device, &(self.devices)()).map_err(SwitchFailure::Resolve)?;
        let sink = (self.open)(chosen.index, VIEWER_SAMPLE_RATE, VIEWER_CHANNELS)
            .map_err(SwitchFailure::Open)?;
        let next_gen = self.sink_gen.saturating_add(1);
        if let Ok(mut slot) = self.sink_slot.lock() {
            *slot = Some(sink);
        }
        self.wake.signal();
        self.sink_gen = next_gen;
        self.applied = chosen.applied.clone();
        self.selection_error = None;
        Ok(chosen.applied)
    }

    /// Synchronously revoke playback ownership and wait briefly (~100 ms max)
    /// for the worker thread to close the WinMM handle.
    pub(crate) fn revoke_and_stop(&mut self) {
        self.owner.revoke();
        self.stop.store(true, Ordering::SeqCst);
        self.wake.signal();
        if let Some(thread) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_millis(100);
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for ViewerPlayout {
    fn drop(&mut self) {
        self.owner.revoke();
        self.stop.store(true, Ordering::SeqCst);
        self.wake.signal();
    }
}

fn run(
    mut sink: Box<dyn Sink>,
    receiver: Receiver<Msg>,
    sink_slot: Arc<Mutex<Option<Box<dyn Sink>>>>,
    audio: ViewerAudioSlot,
    metrics: Arc<ViewerMetrics>,
    stop: Arc<AtomicBool>,
    owner: ViewerOwner,
    wake: Arc<WakeSignal>,
) {
    let _rt_guard = crate::rt_thread::ProAudioGuard::enter();
    let initial = audio.snapshot();
    let mut applied_revision = initial.revision;
    let mut dsp = ViewerDsp::new(initial.config);
    let mut queue: VecDeque<Vec<i16>> = VecDeque::with_capacity(VIEWER_QUEUE_FRAMES);
    let mut out = vec![0_i16; VIEWER_BLOCK_SAMPLES];
    let mut stalled_since: Option<Instant> = None;

    'outer: loop {
        if stop.load(Ordering::SeqCst) || !owner.is_active() {
            break;
        }
        if let Ok(mut slot) = sink_slot.lock() {
            if let Some(next) = slot.take() {
                let mut old = std::mem::replace(&mut sink, next);
                old.close();
                stalled_since = None;
            }
        }
        let mut disconnected = false;
        for _ in 0..32 {
            match receiver.recv_timeout(Duration::ZERO) {
                Ok(Msg::Frame(frame)) => {
                    if queue.len() >= VIEWER_QUEUE_FRAMES {
                        queue.pop_front();
                        metrics.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    queue.push_back(frame);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    disconnected = true;
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
            }
        }
        if disconnected || sink.failed() {
            break;
        }
        let mut filled = 0;
        while sink.writable() && filled < 2 {
            if stop.load(Ordering::SeqCst) || !owner.is_active() {
                break 'outer;
            }
            if audio.revision() != applied_revision {
                let snap = audio.snapshot();
                if snap.revision != applied_revision {
                    dsp.set_config(snap.config);
                    applied_revision = snap.revision;
                }
            }
            let had_frame = if let Some(frame) = queue.pop_front() {
                dsp.process_block(&frame, &mut out);
                true
            } else {
                dsp.process_silence(&mut out);
                false
            };
            if stop.load(Ordering::SeqCst) || !owner.is_active() {
                break 'outer;
            }
            if !sink.write(&out) {
                break;
            }
            stalled_since = None;
            metrics.written_blocks.fetch_add(1, Ordering::Release);
            filled += 1;
            if !had_frame && queue.is_empty() {
                break;
            }
        }
        if sink.failed() || stop.load(Ordering::SeqCst) || !owner.is_active() {
            break;
        }
        if !sink.writable() {
            if sink.buffered_blocks() > 0 {
                let started = *stalled_since.get_or_insert_with(Instant::now);
                if started.elapsed() >= STALL_TIMEOUT {
                    break;
                }
            } else {
                stalled_since = None;
            }
            sink.wait_writable(&wake, BLOCKED_WAIT);
        } else {
            stalled_since = None;
            wake.wait(IDLE_WAIT);
        }
    }
    metrics.running.store(false, Ordering::Release);
    sink.close();
}

/// Outcome of the no-silent-jump policy when software playout is unavailable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViewerFallbackDecision {
    pub(crate) mode: ViewerAudioMode,
    pub(crate) applied_output: Option<String>,
    pub(crate) adm_enabled: bool,
    pub(crate) audible: bool,
    pub(crate) working: bool,
    pub(crate) track_enabled: bool,
}

/// Decide whether ADM 100% fallback is permitted or audio must remain silent.
/// Never falls back to 100% ADM when `muted` or `percent != 100` unless
/// `allow_adm_100` was explicitly set for the session.
pub(crate) fn apply_failure_policy(
    adm: Option<&dyn AdmPlayout>,
    selected_output: Option<&str>,
    config: StreamAudioConfig,
) -> ViewerFallbackDecision {
    if !config.can_fallback_to_adm() {
        if let Some(adm) = adm {
            adm.adm_set_playout(false);
            if adm.adm_running() {
                let _ = adm.adm_stop();
            }
        }
        return ViewerFallbackDecision {
            mode: ViewerAudioMode::MutedOnFailure,
            applied_output: None,
            adm_enabled: false,
            audible: false,
            working: false,
            track_enabled: false,
        };
    }
    let (applied_output, started) = match adm {
        Some(adm) => {
            let outcome = super::output::apply_adm_fallback(adm, selected_output);
            (outcome.applied, outcome.started)
        }
        None => (None, false),
    };
    ViewerFallbackDecision {
        mode: ViewerAudioMode::Adm100,
        applied_output,
        adm_enabled: true,
        audible: started,
        working: started,
        track_enabled: !config.muted && config.percent > 0,
    }
}

/// Session-owned state for the stream viewer's audio pipeline.
pub(super) struct ViewerAudioRuntime {
    pub(super) slot: ViewerAudioSlot,
    pub(super) mode: ViewerAudioMode,
    pub(super) reported: Option<(u64, ViewerAudioMode)>,
    pub(super) playout: Option<ViewerPlayout>,
    pub(super) open_sink: Arc<OpenStereoSink>,
    pub(super) arrived: Arc<Mutex<Option<RtcAudioTrack>>>,
    pub(super) track: Option<RtcAudioTrack>,
    pub(super) task: Option<JoinHandle<()>>,
}

impl ViewerAudioRuntime {
    pub(super) fn new(slot: ViewerAudioSlot) -> Self {
        Self {
            slot,
            mode: ViewerAudioMode::Software,
            reported: None,
            playout: None,
            open_sink: Arc::new(Box::new(default_open_stereo)),
            arrived: Arc::new(Mutex::new(None)),
            track: None,
            task: None,
        }
    }
}

impl Drop for ViewerAudioRuntime {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(mut playout) = self.playout.take() {
            playout.revoke_and_stop();
        }
    }
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_viewer(
        servers: Vec<crate::IceServer>,
        transport_policy: &str,
        output: Option<String>,
        events: &Arc<Events>,
        capture: Arc<crate::voice::CaptureGate>,
        track_notify: Arc<tokio::sync::Notify>,
        video: Arc<crate::video::VideoStore>,
        viewer_audio: ViewerAudioSlot,
    ) -> Result<(Self, ViewerAudioRuntime), &'static str> {
        let controls = crate::Controls {
            output,
            ..crate::Controls::default()
        };
        let mut rt = ViewerAudioRuntime::new(viewer_audio);
        let mut session = Self::build(
            servers,
            transport_policy,
            controls,
            events,
            capture,
            track_notify,
            Some((video, rt.arrived.clone())),
        )?;
        session.adopt_initial_viewer_playout(&mut rt);
        Ok((session, rt))
    }

    fn viewer_adm_allowed(&self) -> bool {
        #[cfg(test)]
        {
            !self.test_no_adm
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    fn viewer_adm(&self) -> &dyn AdmPlayout {
        #[cfg(test)]
        if let Some(adm) = &self.test_adm {
            return adm.as_ref();
        }
        &self.audio
    }

    fn disable_viewer_adm(&self) {
        if self.viewer_adm_allowed() {
            let adm = self.viewer_adm();
            adm.adm_set_playout(false);
            if adm.adm_running() {
                let _ = adm.adm_stop();
            }
        }
    }

    fn report_viewer_audio_mode(
        &self,
        rt: &mut ViewerAudioRuntime,
        events: &Events,
        revision: u64,
        mode: ViewerAudioMode,
    ) {
        if rt.reported != Some((revision, mode)) {
            rt.reported = Some((revision, mode));
            events.push(Event::ViewerAudioMode { revision, mode });
        }
    }

    fn sync_viewer_track_enabled(&self, rt: &ViewerAudioRuntime) {
        let Some(track) = &rt.track else { return };
        let enabled = match rt.mode {
            ViewerAudioMode::Software => rt.playout.is_some(),
            ViewerAudioMode::Adm100 => {
                let cfg = rt.slot.config();
                !cfg.muted && cfg.percent > 0
            }
            ViewerAudioMode::MutedOnFailure => false,
        };
        track.set_enabled(enabled);
    }

    fn attach_viewer_audio_track(&self, rt: &mut ViewerAudioRuntime) {
        if let Some(task) = rt.task.take() {
            task.abort();
        }
        let Some(track) = rt.track.clone() else {
            return;
        };
        if let Some(playout) = &rt.playout {
            track.set_enabled(true);
            rt.task = Some(playout.clip().attach(track, self.runtime.clone()));
        } else {
            self.sync_viewer_track_enabled(rt);
        }
    }

    fn install_viewer_playout(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        playout: ViewerPlayout,
        events: &Events,
        notice: Option<&'static str>,
        initial: bool,
    ) {
        self.disable_viewer_adm();
        let applied = playout.applied();
        let selection_error = playout.selection_error();
        rt.playout = Some(playout);
        rt.mode = ViewerAudioMode::Software;
        if initial {
            self.output.request(applied.clone());
        }
        self.output.confirmed(applied.clone());
        self.controls.output = applied.clone();
        if initial {
            if let Some(message) = selection_error {
                events.push(Event::DeviceError { message });
            }
        } else {
            self.attach_viewer_audio_track(rt);
        }
        events.push(Event::Output {
            applied,
            audible: true,
            working: true,
            error: notice.or(selection_error),
        });
        let revision = rt.slot.revision();
        self.report_viewer_audio_mode(rt, events, revision, ViewerAudioMode::Software);
    }

    /// Initialize viewer stereo software playout or enforce the no-silent-jump policy if opening fails.
    pub(super) fn adopt_initial_viewer_playout(&mut self, rt: &mut ViewerAudioRuntime) {
        let events = self.events.clone();
        let selected = self.controls.output.clone();
        match ViewerPlayout::start_with(selected.as_deref(), rt.slot.clone(), rt.open_sink.clone())
        {
            Ok(playout) => self.install_viewer_playout(rt, playout, &events, None, true),
            Err(_) => self.handle_viewer_playout_failure(
                rt,
                &events,
                "Не удалось открыть программный вывод звука трансляции.",
            ),
        }
    }

    fn handle_viewer_playout_failure(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        events: &Events,
        error_message: &'static str,
    ) {
        if let Some(task) = rt.task.take() {
            task.abort();
        }
        if let Some(mut playout) = rt.playout.take() {
            playout.revoke_and_stop();
        }
        let snap = rt.slot.snapshot();
        let selected = self
            .output
            .selected
            .clone()
            .or_else(|| self.controls.output.clone());
        let decision = {
            let adm = self.viewer_adm_allowed().then(|| self.viewer_adm());
            apply_failure_policy(adm, selected.as_deref(), snap.config)
        };
        rt.mode = decision.mode;
        match decision.mode {
            ViewerAudioMode::MutedOnFailure => {
                self.output.failed();
                self.output_index = None;
                events.push(Event::Output {
                    applied: None,
                    audible: false,
                    working: false,
                    error: Some(error_message),
                });
            }
            ViewerAudioMode::Adm100 => {
                if decision.working {
                    self.output.confirmed(decision.applied_output.clone());
                    self.controls.output = decision.applied_output.clone();
                } else {
                    self.output.failed();
                    self.output_index = None;
                }
                events.push(Event::Output {
                    applied: decision.applied_output,
                    audible: decision.audible,
                    working: decision.working,
                    error: (!decision.working).then_some(error_message),
                });
            }
            ViewerAudioMode::Software => {}
        }
        self.sync_viewer_track_enabled(rt);
        self.report_viewer_audio_mode(rt, events, snap.revision, decision.mode);
    }

    /// Apply a coalesced `ViewerAudioSlot` update without recreating the peer.
    pub(super) fn apply_viewer_audio(&mut self, rt: &mut ViewerAudioRuntime, events: &Events) {
        let snap = rt.slot.snapshot();
        match rt.mode {
            ViewerAudioMode::Software => {
                if let Some(playout) = &rt.playout {
                    playout.wake_config();
                    self.report_viewer_audio_mode(
                        rt,
                        events,
                        snap.revision,
                        ViewerAudioMode::Software,
                    );
                } else {
                    self.handle_viewer_playout_failure(
                        rt,
                        events,
                        "Программный вывод звука трансляции недоступен.",
                    );
                }
            }
            ViewerAudioMode::Adm100 => {
                if !snap.config.can_fallback_to_adm() {
                    self.disable_viewer_adm();
                    rt.mode = ViewerAudioMode::MutedOnFailure;
                    self.output.failed();
                    self.sync_viewer_track_enabled(rt);
                    self.report_viewer_audio_mode(
                        rt,
                        events,
                        snap.revision,
                        ViewerAudioMode::MutedOnFailure,
                    );
                } else {
                    self.sync_viewer_track_enabled(rt);
                    self.report_viewer_audio_mode(
                        rt,
                        events,
                        snap.revision,
                        ViewerAudioMode::Adm100,
                    );
                }
            }
            ViewerAudioMode::MutedOnFailure => {
                if snap.config.can_fallback_to_adm() {
                    self.handle_viewer_playout_failure(
                        rt,
                        events,
                        "Программный вывод звука трансляции недоступен.",
                    );
                } else {
                    self.sync_viewer_track_enabled(rt);
                    self.report_viewer_audio_mode(
                        rt,
                        events,
                        snap.revision,
                        ViewerAudioMode::MutedOnFailure,
                    );
                }
            }
        }
    }

    /// Attach a remote viewer audio track delivered on the WebRTC callback.
    pub(super) fn pump_viewer_tracks(&self, rt: &mut ViewerAudioRuntime) {
        let Some(track) = rt.arrived.lock().ok().and_then(|mut s| s.take()) else {
            return;
        };
        rt.track = Some(track);
        self.attach_viewer_audio_track(rt);
    }

    /// Periodic sink health check for the viewer playout thread.
    pub(super) fn tick_viewer_playout(&mut self, rt: &mut ViewerAudioRuntime, events: &Events) {
        if rt.mode == ViewerAudioMode::Software && rt.playout.as_ref().is_some_and(|p| !p.running())
        {
            self.handle_viewer_playout_failure(
                rt,
                events,
                "Воспроизведение звука трансляции остановилось.",
            );
        }
    }

    /// Hot-unplug check for the viewer output device (1 Hz).
    pub(super) fn check_viewer_devices(&mut self, rt: &mut ViewerAudioRuntime, events: &Events) {
        if self.device_check.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.device_check = Instant::now();
        let Some(id) = self.output.applied.clone().filter(|id| !id.is_empty()) else {
            return;
        };
        match rt.mode {
            ViewerAudioMode::Software if rt.playout.is_some() && resolve_output(&id).is_none() => {
                self.switch_viewer_output(
                    rt,
                    None,
                    events,
                    Some("Устройство воспроизведения отключено, используется системное."),
                );
            }
            ViewerAudioMode::Adm100 if self.audio.resolve(&id, false).is_none() => {
                self.handle_viewer_playout_failure(
                    rt,
                    events,
                    "Устройство воспроизведения отключено.",
                );
            }
            _ => {}
        }
    }

    /// Switch the viewer playout endpoint, recovering back to `Software` when in `Adm100` or `MutedOnFailure`.
    pub(super) fn switch_viewer_output(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        output: Option<String>,
        events: &Events,
        unplug_notice: Option<&'static str>,
    ) {
        if rt.playout.is_some() && !self.output.needs_switch(&output) {
            return;
        }
        self.output.request(output.clone());
        self.controls.output = output.clone();
        let target = output.as_deref().filter(|id| !id.is_empty());
        if let Some(playout) = &mut rt.playout {
            match playout.switch_sink(target) {
                Ok(applied) => {
                    self.output.confirmed(applied.clone());
                    self.controls.output = applied.clone();
                    events.push(Event::Output {
                        applied,
                        audible: true,
                        working: true,
                        error: unplug_notice,
                    });
                    let revision = rt.slot.revision();
                    self.report_viewer_audio_mode(rt, events, revision, ViewerAudioMode::Software);
                }
                Err(err) => {
                    let audible = playout.running();
                    let applied = self.output.applied.clone();
                    if audible {
                        self.output.confirmed(applied.clone());
                    } else {
                        self.output.failed();
                        self.output_index = None;
                    }
                    let reason = match err {
                        SwitchFailure::Resolve(msg) => Some(msg),
                        SwitchFailure::Open(_) => None,
                    };
                    let error = reason.or(Some(if audible {
                        "Не удалось переключить устройство воспроизведения, прежнее работает."
                    } else {
                        "Не удалось переключить звук и восстановить прежнее устройство."
                    }));
                    events.push(Event::Output {
                        applied,
                        audible,
                        working: audible,
                        error,
                    });
                }
            }
            return;
        }
        match ViewerPlayout::start_strict_with(target, rt.slot.clone(), rt.open_sink.clone()) {
            Ok(playout) => self.install_viewer_playout(rt, playout, events, unplug_notice, false),
            Err(_) => self.handle_viewer_playout_failure(
                rt,
                events,
                unplug_notice.unwrap_or("Не удалось переключить устройство воспроизведения."),
            ),
        }
    }

    /// Legacy `Command::ViewOutput` path for non-viewer sessions.
    pub(super) fn apply_legacy_view_output(&mut self, output: Option<String>, events: &Events) {
        if !self.output.needs_switch(&output) {
            return;
        }
        self.output.request(output.clone());
        self.controls.output = output.clone();
        let result = match &output {
            Some(id) if !id.is_empty() => self.switch_device(id, false, events),
            _ => self.switch_device("", false, events),
        };
        if result.switched || result.audible {
            self.output.confirmed(result.applied.clone());
        } else {
            self.output.failed();
            self.output_index = None;
        }
        if result.switched {
            self.controls.output = result.applied.clone();
        }
        let error = (!result.switched).then(|| {
            result.reason.unwrap_or(if result.audible {
                "Не удалось переключить устройство воспроизведения, прежнее работает."
            } else {
                "Не удалось переключить звук и восстановить прежнее устройство."
            })
        });
        events.push(Event::Output {
            applied: result.applied,
            audible: result.audible,
            working: result.switched || result.audible,
            error,
        });
    }
}

#[cfg(test)]
mod tests;
