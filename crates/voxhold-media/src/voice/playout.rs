//! Software playout for the room voice bus.
//!
//! The room session disables the platform ADM playout and feeds decoded remote
//! audio through `mixer` into a WinMM sink. That is the only path in the pinned
//! WebRTC wrapper where a numeric 0–200 % per-participant gain, a local mute
//! that keeps the stored percentage, a limiter and a post-mix meter are real.
//!
//! A stream player keeps its own ADM engine (`stream.rs`): its audio is never
//! part of this mix.
//!
//! Recovery is explicit. A sink that dies or cannot be reopened is retried with
//! a bounded backoff; when the budget is spent the session re-enables the ADM
//! playout and applies only mute there. The UI receives `Event::Audio` after
//! every transition, so it never keeps claiming a mixer that is not running.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
    time::{Duration, Instant},
};

use libwebrtc::{
    audio_frame::AudioFrame,
    audio_stream::native::{NativeAudioStream, NativeAudioStreamOptions},
    audio_track::RtcAudioTrack,
    media_stream_track::RtcTrackState,
};
use tokio_stream::StreamExt;

use super::*;
use crate::mixer::{BLOCK_SAMPLES, Bus, Mixer, PlayoutPhase, PlayoutStats, Source, SourcePool};
#[cfg(test)]
use winmm_out::OpenSink;
use winmm_out::{
    ChosenOutput, OpenEndpointSink, OutputDevice, Sink, SwitchFailure, WAVE_MAPPER, WakeSignal,
    choose_output, output_devices,
};

/// 48 kHz mono, the same rate as the software capture and the tone.
pub(crate) const PLAYOUT_RATE: u32 = 48_000;
/// Whole 10 ms frames a source may run ahead before the queue drops the oldest.
const SOURCE_CHANNEL: usize = 8;
/// How often the playout thread publishes its counters.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
/// Idle silence pacing when the sink is still writable.
const IDLE_WAIT: Duration = Duration::from_millis(10);
/// Bounded wait when all sink buffers are in flight with the driver.
const BLOCKED_WAIT: Duration = Duration::from_millis(50);
/// Maximum consecutive time the driver may keep buffers in flight without
/// completing one before the sink is declared stalled for recovery.
const STALL_TIMEOUT: Duration = Duration::from_millis(1500);
/// Software-sink reopen budget. Each failed open *and* each sink that opened
/// but died before proving stability spends one attempt; the fifth failure
/// switches the session to the ADM fallback instead of retrying forever.
pub(crate) const MAX_OPEN_ATTEMPTS: u8 = 5;
/// Stability proof: the sink must live this long and write this many blocks.
/// A driver can open and fail after the first buffer; two seconds covers a
/// device reset/unplug race, and 50 blocks (0.5 s) prove that PCM was accepted.
pub(crate) const STABLE_AFTER: Duration = Duration::from_secs(2);
pub(crate) const STABLE_BLOCKS: u64 = 50;
/// Slow retry of the ADM path when it could not be started.
const ADM_RETRY: Duration = Duration::from_secs(5);
const REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// How often an attachment task checks whether its remote track ended. The
/// native audio sink has no end callback, so an ended track would otherwise
/// park the task and its mixer source until the session drops.
const TRACK_STATE_POLL: Duration = Duration::from_secs(1);

/// Which playout path owns the room right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlayoutMode {
    Software,
    /// The software mixer could not be kept alive. The ADM plays the room and
    /// only mute is applied; the UI is told through `AppliedAudio`.
    AdmFallback,
}

/// Why the session is reopening the sink. Only the message differs, never the
/// retry policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryCause {
    Resume,
    Sink,
}

#[derive(Clone, Debug)]
pub(crate) struct MixState {
    pub(crate) bus: f64,
    pub(crate) sources: Vec<(String, Source)>,
}

enum Msg {
    Frame(String, u64, Vec<i16>),
}

enum ControlMsg {
    Remove(String, u64),
    Sink(u64, Box<dyn Sink>),
}

#[derive(Clone, Default)]
struct ControlSlot(Arc<Mutex<std::collections::VecDeque<ControlMsg>>>);

impl ControlSlot {
    fn push(&self, msg: ControlMsg) {
        if let Ok(mut queue) = self.0.lock() {
            queue.push_back(msg);
        }
    }

    fn drain_into(&self, out: &mut Vec<ControlMsg>) {
        if let Ok(mut queue) = self.0.lock() {
            out.extend(queue.drain(..));
        }
    }
}

mod epochs;
use epochs::apply_frame;
#[cfg(test)]
use epochs::{Epoch, Epochs};
pub(crate) use epochs::{EpochTable, PlayoutOwner};

/// Take the decoded PCM out of a native frame. The pinned `libwebrtc` sink
/// stores an owned `Vec` in `Cow`, so `into_owned` moves that buffer instead of
/// allocating and copying a second one per 10 ms block.
fn take_frame_data(frame: AudioFrame<'_>) -> Vec<i16> {
    frame.data.into_owned()
}

/// Bounded, coalesced state slot. A busy frame channel must never lose a gain
/// snapshot: the newest snapshot waits here until the mixer thread takes it.
#[derive(Clone, Default)]
struct StateSlot(Arc<Mutex<Option<MixState>>>);

impl StateSlot {
    fn store(&self, state: MixState) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(state);
        }
    }

    fn take(&self) -> Option<MixState> {
        self.0.lock().ok()?.take()
    }
}

mod tap;
use tap::Tap;
pub(crate) use tap::TapReceiver;
mod tracks;
pub(crate) use tracks::TrackSet;

/// Identifies one mixer generation. A task recorded against an older serial
/// belongs to a replaced playout and must not be trusted again.
static MIXER_SERIAL: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Metrics {
    level: AtomicU32,
    peak: AtomicU32,
    underruns: AtomicU64,
    dropped: AtomicU64,
    /// Frames dropped by the bounded source channel, before the mixer queue.
    queue_dropped: AtomicU64,
    p95_micros: AtomicU32,
    latency_ms: AtomicU32,
    limited_blocks: AtomicU64,
    limiter_releases: AtomicU64,
    blocks: AtomicU64,
    /// Blocks accepted by the sink that is installed *now*. The worker resets
    /// it when a `Msg::Sink` replaces the device, so both the reported value and
    /// the stability proof belong to that device only.
    sink_blocks: AtomicU64,
    /// Generation of the sink currently installed on the worker thread. Any
    /// poll before the worker processes `Msg::Sink` sees `installed_gen !=
    /// sink_gen` and reads `blocks_written = 0` / `stable() == false`.
    installed_gen: AtomicU64,
    running: AtomicBool,
}

impl Metrics {
    fn publish(&self, mixer: &Mixer, pool: &SourcePool, latency_ms: u16, running: bool) {
        self.level.store(mixer.level().to_bits(), Ordering::Relaxed);
        self.peak.store(mixer.peak().to_bits(), Ordering::Relaxed);
        self.underruns.store(pool.starved(), Ordering::Relaxed);
        self.dropped.store(
            pool.dropped()
                .saturating_add(self.queue_dropped.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
        self.p95_micros
            .store(mixer.stats().p95_micros(), Ordering::Relaxed);
        self.latency_ms
            .store(u32::from(latency_ms), Ordering::Relaxed);
        self.limited_blocks
            .store(mixer.limited_blocks(), Ordering::Relaxed);
        self.limiter_releases
            .store(mixer.limiter_releases(), Ordering::Relaxed);
        self.blocks.store(mixer.stats().blocks(), Ordering::Relaxed);
        self.running.store(running, Ordering::Relaxed);
    }

    fn snapshot(&self) -> PlayoutStats {
        PlayoutStats {
            level: f32::from_bits(self.level.load(Ordering::Relaxed)),
            peak: f32::from_bits(self.peak.load(Ordering::Relaxed)),
            underruns: self.underruns.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            p95_micros: self.p95_micros.load(Ordering::Relaxed),
            latency_ms: self.latency_ms.load(Ordering::Relaxed) as u16,
            limited_blocks: self.limited_blocks.load(Ordering::Relaxed),
            limiter_releases: self.limiter_releases.load(Ordering::Relaxed),
            blocks: self.blocks.load(Ordering::Relaxed),
            blocks_written: self.sink_blocks.load(Ordering::Relaxed),
            receivers: 0,
            attachments: 0,
            reconnects: 0,
            running: self.running.load(Ordering::Relaxed),
            phase: PlayoutPhase::Opening,
        }
    }
}

/// Reopen scheduling shared by resume and sink failure. An open is not a
/// recovery: it moves to `Unstable` and only a proven-stable sink clears the
/// failure budget. The unit tests drive this exact type.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SinkRecovery {
    failures: u8,
    next_at: Instant,
    phase: PlayoutPhase,
}

impl Default for SinkRecovery {
    fn default() -> Self {
        Self {
            failures: 0,
            next_at: Instant::now(),
            phase: PlayoutPhase::Opening,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureOutcome {
    Retry(Duration),
    AdmFallback,
}

impl SinkRecovery {
    pub(crate) fn phase(&self) -> PlayoutPhase {
        self.phase
    }

    #[cfg(test)]
    pub(crate) fn failures(&self) -> u8 {
        self.failures
    }

    pub(crate) fn due(&self, now: Instant) -> bool {
        now >= self.next_at
    }

    /// A successful open is only the start of the proof window.
    pub(crate) fn opened(&mut self) {
        self.phase = PlayoutPhase::Unstable;
    }

    /// The sink lived long enough and wrote real blocks: the budget is clear.
    pub(crate) fn mark_stable(&mut self) {
        if self.phase != PlayoutPhase::Unstable {
            return;
        }
        self.failures = 0;
        self.phase = PlayoutPhase::Stable;
    }

    /// Resume keeps the spent budget: a resumed system must not get five fresh
    /// attempts for every suspend.
    pub(crate) fn reset_for_resume(&mut self, now: Instant) {
        self.phase = PlayoutPhase::Opening;
        self.next_at = now;
    }

    /// Record one failed open or one sink that died before proving stability.
    /// Both spend the same budget; the fifth failure asks for the ADM fallback.
    pub(crate) fn record_failure(&mut self, now: Instant) -> FailureOutcome {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= MAX_OPEN_ATTEMPTS {
            self.phase = PlayoutPhase::AdmFallback;
            return FailureOutcome::AdmFallback;
        }
        let delay = match self.failures {
            1 => Duration::from_millis(500),
            2 => Duration::from_secs(1),
            3 => Duration::from_secs(2),
            _ => Duration::from_secs(4),
        };
        self.phase = PlayoutPhase::Opening;
        self.next_at = now + delay;
        FailureOutcome::Retry(delay)
    }

    pub(crate) fn to_adm(&mut self) {
        self.phase = PlayoutPhase::AdmFallback;
    }

    /// A sink that opened and died before proving stability spends the same
    /// budget as an open that never succeeded. This is the only accounting for
    /// the "opened but died" path; removing it would make the ladder endless.
    pub(crate) fn sink_died(&mut self, now: Instant) -> FailureOutcome {
        self.record_failure(now)
    }
}

/// Slow retry slot for the platform path. It has no budget: the ADM is the
/// last audible path, so it keeps being restarted every few seconds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RetryAt {
    next_at: Instant,
}

impl Default for RetryAt {
    fn default() -> Self {
        Self {
            next_at: Instant::now(),
        }
    }
}

impl RetryAt {
    pub(crate) fn due(&self, now: Instant) -> bool {
        now >= self.next_at
    }

    pub(crate) fn schedule(&mut self, now: Instant, delay: Duration) {
        self.next_at = now + delay;
    }
}

/// ADM health: initialized is not enough when audio is actually expected. The
/// cumulative played duration must move; a startup grace covers the first
/// stats report, as for capture. A room with no inbound audio tracks is
/// *unknown*, not broken: restarting the ADM every few seconds in an empty
/// room would only add noise and messages.
pub(crate) fn adm_playout_ok(
    running: bool,
    inbound_audio: bool,
    since_start: Duration,
    duration_seen: bool,
    since_progress: Duration,
) -> bool {
    if !running {
        return false;
    }
    if !inbound_audio {
        return true;
    }
    if since_start < INPUT_CAPTURE_GRACE {
        return true;
    }
    // A missing stats report is also unknown; only stale, previously observed
    // progress proves that the platform path stopped delivering PCM.
    !duration_seen || since_progress < Duration::from_secs(2)
}

/// One bounded open attempt shared by resume and the sink-health tick. The
/// test drives this exact function with a fake factory.
#[cfg(test)]
pub(crate) fn open_sink(
    open: &Arc<OpenSink>,
    device: Option<&str>,
    recovery: &mut SinkRecovery,
    now: Instant,
) -> Result<Playout, FailureOutcome> {
    match Playout::start_with(device, open.clone()) {
        Ok(playout) => {
            recovery.opened();
            Ok(playout)
        }
        Err(_) => Err(recovery.record_failure(now)),
    }
}

pub(crate) fn open_sink_endpoint(
    open: &Arc<OpenEndpointSink>,
    device: Option<&str>,
    recovery: &mut SinkRecovery,
    now: Instant,
) -> Result<Playout, FailureOutcome> {
    match Playout::start_with_endpoint(device, Arc::new(output_devices), open.clone()) {
        Ok(playout) => {
            recovery.opened();
            Ok(playout)
        }
        Err(_) => Err(recovery.record_failure(now)),
    }
}

/// The software room playout. The sink thread is released by dropping this
/// value; the media worker never joins it.
pub(crate) struct Playout {
    controls: ControlSlot,
    clip: PlayoutClip,
    metrics: Arc<Metrics>,
    state: StateSlot,
    tap: Tap,
    open: Arc<OpenEndpointSink>,
    /// Generation of this mixer, used to tell a current attachment task from
    /// one bound to a replaced playout.
    serial: u64,
    owner: PlayoutOwner,
    epochs: EpochTable,
    /// Non-blocking shutdown signal; `Drop` sets it instead of sending on a
    /// possibly full channel.
    stop: Arc<AtomicBool>,
    wake: Arc<WakeSignal>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Proof window of the current sink. The worker resets the per-sink block
    /// counter and installs the generation when it replaces the device, so
    /// replacing the sink restarts the window and a queued/stalled swap cannot
    /// inherit the old proof.
    stability: Arc<Mutex<Stability>>,
    sink_gen: u64,
    /// Stable id of the device that was actually opened; `None` is the Windows
    /// default. This differs from the request when a legacy id was migrated or
    /// a removed selection fell back to the default.
    applied: Option<String>,
    /// Why a saved non-empty id was replaced by the default, if it was.
    selection_error: Option<&'static str>,
    /// Enumerates output devices. Injectable so switching and resolution can
    /// be driven with fake hardware in tests.
    devices: Arc<DeviceList>,
}

/// Render-device enumeration seam shared by the initial open and later switches.
pub(super) type DeviceList = dyn Fn() -> Vec<OutputDevice> + Send + Sync;

#[derive(Clone, Copy, Debug)]
struct Stability {
    since: Instant,
    generation: u64,
}

/// A cheap handle a source task uses to push decoded frames.
#[derive(Clone)]
pub(crate) struct PlayoutClip {
    sender: SyncSender<Msg>,
    controls: ControlSlot,
    metrics: Arc<Metrics>,
    epochs: EpochTable,
    owner: Option<PlayoutOwner>,
    wake: Arc<WakeSignal>,
}

impl PlayoutClip {
    fn send(&self, message: Msg) -> bool {
        match self.sender.try_send(message) {
            Ok(()) => {
                self.wake.signal();
                true
            }
            Err(TrySendError::Full(_)) => {
                self.metrics.queue_dropped.fetch_add(1, Ordering::Relaxed);
                self.wake.signal();
                true
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Queue one decoded 10 ms frame. A full channel drops this frame and keeps
    /// the source alive; only a closed, stale, or revoked playout ends the task.
    pub(crate) fn push_frame(&self, track_id: &str, epoch: u64, block: Vec<i16>) -> bool {
        if self.owner.as_ref().is_some_and(|owner| !owner.is_active()) {
            return false;
        }
        if !self.epochs.is_active(track_id, epoch) {
            return false;
        }
        self.send(Msg::Frame(track_id.to_owned(), epoch, block))
    }

    pub(crate) fn remove_source(&self, track_id: &str, epoch: u64) {
        self.controls
            .push(ControlMsg::Remove(track_id.to_owned(), epoch));
        self.wake.signal();
    }

    /// Attach a decoded remote track using a pre-activated generation.
    pub(crate) fn attach_with_epoch(
        &self,
        track_id: String,
        epoch: u64,
        track: RtcAudioTrack,
        runtime: tokio::runtime::Handle,
    ) -> tokio::task::JoinHandle<()> {
        let clip = self.clone();
        runtime.spawn(async move {
            // The sink produces no end callback; a clone of the track lets the
            // task notice `Ended` instead of waiting for a closed queue forever.
            let state = track.clone();
            let mut stream = NativeAudioStream::with_options(
                track,
                PLAYOUT_RATE as i32,
                1,
                NativeAudioStreamOptions {
                    queue_size_frames: Some(SOURCE_CHANNEL),
                },
            );
            let mut poll = tokio::time::interval(TRACK_STATE_POLL);
            poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    // `next` only polls the frame queue, so dropping its future
                    // on the state tick loses no frame.
                    frame = stream.next() => match frame {
                        Some(frame) => {
                            if !clip.push_frame(&track_id, epoch, take_frame_data(frame)) {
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
            clip.remove_source(&track_id, epoch);
        })
    }
}

#[cfg(test)]
fn adapt_open_sink(open: Arc<OpenSink>) -> Arc<OpenEndpointSink> {
    Arc::new(Box::new(move |_endpoint, index, rate| open(index, rate)))
}

impl Playout {
    /// Production constructor using WASAPI shared mode (`eCommunications`) with
    /// WinMM fallback for legacy drivers.
    pub(crate) fn start_production(device: Option<&str>) -> Result<Self, String> {
        let open: Arc<OpenEndpointSink> = Arc::new(Box::new(super::wasapi_out::open_room_sink));
        Self::start_with_endpoint(device, Arc::new(output_devices), open)
    }

    /// Injectable constructor used by the recovery tests. A stale selected
    /// endpoint falls back to the Windows default so the room stays audible;
    /// the caller reports the applied choice through its normal output event.
    #[cfg(test)]
    pub(crate) fn start_with(device: Option<&str>, open: Arc<OpenSink>) -> Result<Self, String> {
        Self::start_with_endpoint(device, Arc::new(output_devices), adapt_open_sink(open))
    }

    /// Test-only constructor with a fake device list, so a removed selection or
    /// a duplicate name is exercised without real hardware.
    #[cfg(test)]
    pub(crate) fn start_with_devices(
        device: Option<&str>,
        devices: Arc<DeviceList>,
        open: Arc<OpenSink>,
    ) -> Result<Self, String> {
        Self::start_with_endpoint(device, devices, adapt_open_sink(open))
    }

    pub(crate) fn start_with_endpoint(
        device: Option<&str>,
        devices: Arc<DeviceList>,
        open: Arc<OpenEndpointSink>,
    ) -> Result<Self, String> {
        // A saved device that no longer resolves keeps the room audible on the
        // Windows default; the actual applied id is exposed to the caller so
        // the UI is not told the saved device is running.
        let (chosen, selection_error) = match choose_output(device, &devices()) {
            Ok(chosen) => (chosen, None),
            Err(reason) => (
                ChosenOutput {
                    index: WAVE_MAPPER,
                    applied: None,
                    endpoint: None,
                },
                Some(reason),
            ),
        };
        let sink = open(chosen.endpoint.as_deref(), chosen.index, PLAYOUT_RATE)?;
        let (sender, receiver) = sync_channel(SOURCE_CHANNEL * 8);
        let metrics = Arc::new(Metrics::default());
        // A freshly opened sink is running until the thread proves otherwise;
        // the old `started < 250 ms` shortcut hid an immediate failure.
        metrics.running.store(true, Ordering::Relaxed);
        metrics.installed_gen.store(1, Ordering::Release);
        let worker_metrics = metrics.clone();
        let state = StateSlot::default();
        let worker_state = state.clone();
        let tap = Tap::default();
        let worker_tap = tap.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let wake = Arc::new(WakeSignal::new());
        let worker_wake = wake.clone();
        let stability = Arc::new(Mutex::new(Stability {
            since: Instant::now(),
            generation: 1,
        }));
        let worker_stability = stability.clone();
        let serial = MIXER_SERIAL.fetch_add(1, Ordering::Relaxed) + 1;
        let owner = PlayoutOwner::new(serial);
        let worker_owner = owner.clone();
        let epochs = EpochTable::default();
        let worker_epochs = epochs.clone();
        let controls = ControlSlot::default();
        let worker_controls = controls.clone();
        let thread = std::thread::Builder::new()
            .name("voxhold-playout".into())
            .spawn(move || {
                run(
                    sink,
                    receiver,
                    worker_controls,
                    worker_metrics,
                    worker_state,
                    worker_tap,
                    worker_stop,
                    worker_stability,
                    worker_owner,
                    worker_epochs,
                    worker_wake,
                )
            })
            .map_err(|error| format!("Не удалось запустить микшер: {error}"))?;
        let clip = PlayoutClip {
            sender,
            controls: controls.clone(),
            metrics: metrics.clone(),
            epochs: epochs.clone(),
            owner: Some(owner.clone()),
            wake: wake.clone(),
        };
        Ok(Self {
            controls,
            clip,
            metrics,
            state,
            tap,
            open,
            serial,
            owner,
            epochs,
            stop,
            wake,
            thread: Some(thread),
            stability,
            sink_gen: 1,
            applied: chosen.applied,
            selection_error,
            devices,
        })
    }

    /// Stable id of the device this sink opened, or `None` for the default.
    pub(crate) fn applied(&self) -> Option<String> {
        self.applied.clone()
    }

    /// Why the requested saved id was replaced by the default, if it was.
    pub(crate) fn selection_error(&self) -> Option<&'static str> {
        self.selection_error
    }

    /// Resolve a request against the current device list without opening it.
    pub(crate) fn resolve(&self, device: Option<&str>) -> Result<Option<String>, &'static str> {
        choose_output(device, &(self.devices)()).map(|chosen| chosen.applied)
    }

    /// Switch the sink. The new device is opened on the media worker first, so
    /// a failure can be rolled back by the caller without touching the old
    /// sink. Returns the stable id that was actually opened (`None` for the
    /// default); an unresolvable or ambiguous id is an error and leaves the old
    /// sink untouched.
    pub(crate) fn switch_sink(
        &mut self,
        device: Option<&str>,
    ) -> Result<Option<String>, SwitchFailure> {
        let chosen = choose_output(device, &(self.devices)()).map_err(SwitchFailure::Resolve)?;
        let sink = (self.open)(chosen.endpoint.as_deref(), chosen.index, PLAYOUT_RATE)
            .map_err(SwitchFailure::Open)?;
        self.install_new_sink(sink, chosen.applied.clone());
        Ok(chosen.applied)
    }

    /// Reopen the system default endpoint after a Windows default-device change.
    pub(crate) fn reopen_default(&mut self) -> Result<(), SwitchFailure> {
        let sink = (self.open)(None, WAVE_MAPPER, PLAYOUT_RATE).map_err(SwitchFailure::Open)?;
        self.install_new_sink(sink, None);
        Ok(())
    }

    fn install_new_sink(&mut self, sink: Box<dyn Sink>, applied: Option<String>) {
        let next_gen = self.sink_gen.saturating_add(1);
        self.controls.push(ControlMsg::Sink(next_gen, sink));
        self.wake.signal();
        // The new device has to prove itself from scratch. Its per-sink block
        // counter and installed generation are updated by the worker when the
        // swap is installed, so the old sink's writes and elapsed time can
        // never count toward the new proof.
        self.sink_gen = next_gen;
        self.applied = applied;
        self.selection_error = None;
        if let Ok(mut stability) = self.stability.lock() {
            *stability = Stability {
                since: Instant::now(),
                generation: next_gen,
            };
        }
    }

    pub(crate) fn set_state(&self, mut state: MixState) {
        state.sources.sort_by(|a, b| a.0.cmp(&b.0));
        self.state.store(state);
        self.wake.signal();
    }

    pub(crate) fn clip(&self) -> PlayoutClip {
        self.clip.clone()
    }

    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    pub(crate) fn epochs(&self) -> &EpochTable {
        &self.epochs
    }

    #[cfg(test)]
    pub(crate) fn owner(&self) -> PlayoutOwner {
        self.owner.clone()
    }

    /// Synchronously revoke playback ownership and wait briefly (~100 ms max)
    /// for the playout thread to finish closing the sink before a replacement
    /// or ADM fallback opens audio.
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

    /// Post-mix subscription for the W07 recorder. No consumer is wired in this
    /// stage; the seam is tested with the mixer's synthetic blocks.
    #[allow(dead_code)]
    pub(crate) fn tap(&self) -> TapReceiver {
        self.tap.subscribe()
    }

    pub(crate) fn stats(&self) -> PlayoutStats {
        let mut stats = self.metrics.snapshot();
        if self.metrics.installed_gen.load(Ordering::Acquire) != self.sink_gen {
            stats.blocks_written = 0;
        }
        stats
    }

    pub(crate) fn running(&self) -> bool {
        self.stats().running
    }

    /// A sink proves stability by living `STABLE_AFTER` and accepting
    /// `STABLE_BLOCKS` whole blocks since the current sink was installed. The
    /// generation check ensures a pending `Msg::Sink` cannot inherit the old
    /// sink's blocks or elapsed time.
    pub(crate) fn stable(&self, now: Instant) -> bool {
        if self.metrics.installed_gen.load(Ordering::Acquire) != self.sink_gen {
            return false;
        }
        let Ok(stability) = self.stability.lock() else {
            return false;
        };
        stability.generation == self.sink_gen
            && now.duration_since(stability.since) >= STABLE_AFTER
            && self.metrics.sink_blocks.load(Ordering::Acquire) >= STABLE_BLOCKS
    }

    #[cfg(test)]
    pub(crate) fn written_blocks(&self) -> u64 {
        if self.metrics.installed_gen.load(Ordering::Acquire) != self.sink_gen {
            0
        } else {
            self.metrics.sink_blocks.load(Ordering::Acquire)
        }
    }

    #[cfg(test)]
    pub(crate) fn test_rewind_start(&self, by: Duration) {
        if let Ok(mut stability) = self.stability.lock() {
            stability.since = stability.since.checked_sub(by).unwrap_or(stability.since);
        }
    }

    #[cfg(test)]
    pub(crate) fn test_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.signal();
    }
}

impl Drop for Playout {
    fn drop(&mut self) {
        // Non-blocking: revoke ownership immediately and signal stop without
        // blocking a UI-driven teardown if the driver handle is wedged.
        self.owner.revoke();
        self.stop.store(true, Ordering::SeqCst);
        self.wake.signal();
        if let Some(thread) = self.thread.take() {
            drop(thread);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    mut sink: Box<dyn Sink>,
    receiver: Receiver<Msg>,
    controls: ControlSlot,
    metrics: Arc<Metrics>,
    state: StateSlot,
    tap: Tap,
    stop: Arc<AtomicBool>,
    stability: Arc<Mutex<Stability>>,
    owner: PlayoutOwner,
    mut epochs: EpochTable,
    wake: Arc<WakeSignal>,
) {
    let _rt_guard = crate::rt_thread::ProAudioGuard::enter();
    let _com_guard = super::wasapi_out::ComGuard::init();
    let mut mixer = Mixer::default();
    let mut pool = SourcePool::default();
    let mut block = vec![0_i16; BLOCK_SAMPLES];
    let mut pending_controls = Vec::new();
    let mut last_publish = Instant::now();
    let mut stalled_since: Option<Instant> = None;
    'outer: loop {
        if stop.load(Ordering::SeqCst) || !owner.is_active() {
            break;
        }
        controls.drain_into(&mut pending_controls);
        for msg in pending_controls.drain(..) {
            match msg {
                ControlMsg::Remove(id, epoch) => {
                    if epochs.ended(&id, epoch) {
                        pool.remove(&id);
                        mixer.remove_source(&id);
                    }
                }
                ControlMsg::Sink(next_gen, next) => {
                    let mut old = std::mem::replace(&mut sink, next);
                    old.close();
                    stalled_since = None;
                    metrics.sink_blocks.store(0, Ordering::Release);
                    if let Ok(mut stability) = stability.lock() {
                        *stability = Stability {
                            since: Instant::now(),
                            generation: next_gen,
                        };
                    }
                    metrics.installed_gen.store(next_gen, Ordering::Release);
                }
            }
        }
        let mut stopped = false;
        for _ in 0..64 {
            match receiver.recv_timeout(Duration::ZERO) {
                Ok(Msg::Frame(id, epoch, frame)) => {
                    apply_frame(&mut epochs, &mut pool, &id, epoch, frame);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    stopped = true;
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
            }
        }
        if stopped {
            break 'outer;
        }
        if let Some(state) = state.take() {
            mixer.set_bus_gain(Bus::Voice, state.bus);
            let wanted: BTreeMap<&str, Source> = state
                .sources
                .iter()
                .map(|(id, source)| (id.as_str(), *source))
                .collect();
            mixer.clear_sources();
            for (id, source) in &wanted {
                mixer.set_source(id, *source);
                pool.ensure(id);
            }
            let stale: Vec<String> = pool
                .ids()
                .filter(|id| !wanted.contains_key(id.as_str()))
                .cloned()
                .collect();
            for id in stale {
                pool.remove(&id);
                mixer.remove_source(&id);
            }
        }
        if sink.failed() {
            break;
        }
        // The device clock paces the mixer: one 10 ms block per free buffer.
        let mut filled = 0;
        while sink.writable() && filled < 2 {
            if stop.load(Ordering::SeqCst) || !owner.is_active() {
                break 'outer;
            }
            let started = Instant::now();
            mixer.render(Bus::Voice, &mut pool, &mut block);
            mixer
                .stats_mut()
                .record_latency(started.elapsed().as_micros() as u32);
            // W07's recorder receives the limited room mix here.
            tap.emit(&block);
            if stop.load(Ordering::SeqCst) || !owner.is_active() {
                break 'outer;
            }
            if !sink.write(&block) {
                break;
            }
            stalled_since = None;
            metrics.sink_blocks.fetch_add(1, Ordering::Release);
            filled += 1;
            // Without attached sources, keep the device alive with silence but
            // do not spin through the buffers faster than real time.
            if pool.len() == 0 {
                break;
            }
        }
        if last_publish.elapsed() >= PUBLISH_INTERVAL {
            let latency = sink.buffered_blocks().saturating_mul(10);
            metrics.publish(&mixer, &pool, latency, !sink.failed());
            last_publish = Instant::now();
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
    metrics.publish(&mixer, &pool, 0, false);
    sink.close();
}

mod session;

#[cfg(test)]
mod alloc_tests;
#[cfg(test)]
mod observability_tests;
#[cfg(test)]
mod output_tests;
#[cfg(test)]
mod single_path_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wakeup_tests;
