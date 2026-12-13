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

#[cfg(test)]
use super::platform::AdmPlayout;
use super::winmm_out::{
    ChosenOutput, OutputDevice, Sink, SwitchFailure, WAVE_MAPPER, WakeSignal, choose_output,
    output_devices,
};
use crate::viewer_audio::ViewerAudioSlot;
#[cfg(test)]
use crate::viewer_audio::{StreamAudioConfig, ViewerAudioMode};

mod dsp;
pub(crate) use dsp::VIEWER_BLOCK_SAMPLES;
#[cfg(test)]
pub(crate) use dsp::{RAMP_FRAMES, VIEWER_BLOCK_FRAMES, VIEWER_LIMIT_CEILING};
use dsp::{ViewerDsp, ViewerOwner};
mod runtime;
pub(super) use runtime::ViewerAudioRuntime;
#[cfg(test)]
pub(crate) use runtime::apply_failure_policy;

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

#[cfg(test)]
pub(crate) type OpenStereoSink =
    Box<dyn Fn(u32, u32, u16) -> Result<Box<dyn Sink>, String> + Send + Sync>;
pub(crate) type OpenEndpointStereoSink =
    Box<dyn Fn(Option<&str>, u32, u32, u16) -> Result<Box<dyn Sink>, String> + Send + Sync>;
pub(super) type DeviceList = dyn Fn() -> Vec<OutputDevice> + Send + Sync;

pub(crate) fn default_open_endpoint_stereo(
    endpoint: Option<&str>,
    index: u32,
    rate: u32,
    channels: u16,
) -> Result<Box<dyn Sink>, String> {
    super::wasapi_out::open_viewer_sink(endpoint, index, rate, channels)
}

#[cfg(test)]
pub(super) fn adapt_open_stereo(open: Arc<OpenStereoSink>) -> Arc<OpenEndpointStereoSink> {
    Arc::new(Box::new(move |_endpoint, index, rate, channels| {
        open(index, rate, channels)
    }))
}

enum Msg {
    Frame(Vec<i16>),
}

#[derive(Default)]
struct ViewerMetrics {
    running: AtomicBool,
    dropped: AtomicU64,
    written_blocks: AtomicU64,
    installed_gen: AtomicU64,
}

#[derive(Clone, Copy)]
struct Stability {
    since: Instant,
    generation: u64,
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
    sink_slot: Arc<Mutex<VecDeque<(u64, Box<dyn Sink>)>>>,
    clip: ViewerPlayoutClip,
    metrics: Arc<ViewerMetrics>,
    open: Arc<OpenEndpointStereoSink>,
    devices: Arc<DeviceList>,
    owner: ViewerOwner,
    stop: Arc<AtomicBool>,
    wake: Arc<WakeSignal>,
    thread: Option<std::thread::JoinHandle<()>>,
    stability: Arc<Mutex<Stability>>,
    sink_gen: u64,
    applied: Option<String>,
    selection_error: Option<&'static str>,
}

impl ViewerPlayout {
    #[cfg(test)]
    pub(crate) fn start_with_devices(
        device: Option<&str>,
        audio: ViewerAudioSlot,
        devices: Arc<DeviceList>,
        open: Arc<OpenStereoSink>,
        strict: bool,
    ) -> Result<Self, String> {
        Self::start_with_endpoint(device, audio, devices, adapt_open_stereo(open), strict)
    }

    pub(crate) fn start_with_endpoint(
        device: Option<&str>,
        audio: ViewerAudioSlot,
        devices: Arc<DeviceList>,
        open: Arc<OpenEndpointStereoSink>,
        strict: bool,
    ) -> Result<Self, String> {
        let (chosen, selection_error) = match choose_output(device, &devices()) {
            Ok(chosen) => (chosen, None),
            Err(reason) if !strict => (
                ChosenOutput {
                    index: WAVE_MAPPER,
                    applied: None,
                    endpoint: None,
                },
                Some(reason),
            ),
            Err(reason) => return Err(reason.to_owned()),
        };
        let sink = open(
            chosen.endpoint.as_deref(),
            chosen.index,
            VIEWER_SAMPLE_RATE,
            VIEWER_CHANNELS,
        )?;
        let (sender, receiver) = sync_channel(VIEWER_QUEUE_FRAMES * 2);
        let metrics = Arc::new(ViewerMetrics::default());
        metrics.running.store(true, Ordering::Release);
        metrics.installed_gen.store(1, Ordering::Release);
        let owner = ViewerOwner::new();
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(WakeSignal::new());
        let stability = Arc::new(Mutex::new(Stability {
            since: Instant::now(),
            generation: 1,
        }));
        let worker_metrics = metrics.clone();
        let worker_owner = owner.clone();
        let worker_stop = stop.clone();
        let worker_wake = wake.clone();
        let worker_stability = stability.clone();
        let sink_slot: Arc<Mutex<VecDeque<(u64, Box<dyn Sink>)>>> =
            Arc::new(Mutex::new(VecDeque::new()));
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
                    worker_stability,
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
            stability,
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

    pub(crate) fn stable(&self, now: Instant) -> bool {
        if self.metrics.installed_gen.load(Ordering::Acquire) != self.sink_gen {
            return false;
        }
        let Ok(stability) = self.stability.lock() else {
            return false;
        };
        stability.generation == self.sink_gen
            && now.duration_since(stability.since) >= super::playout::STABLE_AFTER
            && self.metrics.written_blocks.load(Ordering::Acquire) >= super::playout::STABLE_BLOCKS
    }

    #[cfg(test)]
    pub(crate) fn written_blocks(&self) -> u64 {
        self.metrics.written_blocks.load(Ordering::Acquire)
    }

    /// Wake the playout thread immediately after a `ViewerAudioSlot` update.
    pub(crate) fn wake_config(&self) {
        self.wake.signal();
    }

    /// Switch to another stereo endpoint without disturbing the peer.
    pub(crate) fn switch_sink(
        &mut self,
        device: Option<&str>,
    ) -> Result<Option<String>, SwitchFailure> {
        let chosen = choose_output(device, &(self.devices)()).map_err(SwitchFailure::Resolve)?;
        let sink = (self.open)(
            chosen.endpoint.as_deref(),
            chosen.index,
            VIEWER_SAMPLE_RATE,
            VIEWER_CHANNELS,
        )
        .map_err(SwitchFailure::Open)?;
        self.install_new_sink(sink, chosen.applied.clone());
        Ok(chosen.applied)
    }

    /// Reopen the Windows default endpoint after a default-device change.
    pub(crate) fn reopen_default(&mut self) -> Result<(), SwitchFailure> {
        let sink = (self.open)(None, WAVE_MAPPER, VIEWER_SAMPLE_RATE, VIEWER_CHANNELS)
            .map_err(SwitchFailure::Open)?;
        self.install_new_sink(sink, None);
        Ok(())
    }

    fn install_new_sink(&mut self, sink: Box<dyn Sink>, applied: Option<String>) {
        let next_gen = self.sink_gen.saturating_add(1);
        if let Ok(mut slot) = self.sink_slot.lock() {
            slot.push_back((next_gen, sink));
        }
        self.wake.signal();
        self.sink_gen = next_gen;
        self.applied = applied;
        self.selection_error = None;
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

#[allow(clippy::too_many_arguments)]
fn run(
    mut sink: Box<dyn Sink>,
    receiver: Receiver<Msg>,
    sink_slot: Arc<Mutex<VecDeque<(u64, Box<dyn Sink>)>>>,
    audio: ViewerAudioSlot,
    metrics: Arc<ViewerMetrics>,
    stop: Arc<AtomicBool>,
    owner: ViewerOwner,
    wake: Arc<WakeSignal>,
    stability: Arc<Mutex<Stability>>,
) {
    let _rt_guard = crate::rt_thread::ProAudioGuard::enter();
    let _com_guard = super::wasapi_out::ComGuard::init();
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
        let pending_sinks: Vec<(u64, Box<dyn Sink>)> = sink_slot
            .lock()
            .map(|mut slot| slot.drain(..).collect())
            .unwrap_or_default();
        let mut latest: Option<(u64, Box<dyn Sink>)> = None;
        for cur in pending_sinks {
            if let Some((_, mut skipped)) = latest.replace(cur) {
                skipped.close();
            }
        }
        if let Some((latest_gen, next)) = latest {
            let mut old = std::mem::replace(&mut sink, next);
            old.close();
            stalled_since = None;
            metrics.written_blocks.store(0, Ordering::Release);
            metrics.installed_gen.store(latest_gen, Ordering::Release);
            if let Ok(mut stability) = stability.lock() {
                *stability = Stability {
                    since: Instant::now(),
                    generation: latest_gen,
                };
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

#[cfg(test)]
mod tests;
