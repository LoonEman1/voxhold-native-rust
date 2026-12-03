//! Multi-process monitor mixer core.
//!
//! The monitor scope captures one process-loopback client per safe root from a
//! [`CapturePlan`](super::plan::CapturePlan) and mixes them into the one stereo
//! 48 kHz track the publisher engine already consumes. The publication wiring
//! in [`super::wire`] resolves and starts this mixer; this module itself never
//! falls back to a whole-device capture.
//!
//! Contract:
//! - [`MultiSourceProducer`] implements [`AudioProducer`](super::AudioProducer)
//!   and returns exactly one stereo 10 ms block per call, including silence.
//! - Every root has its own bounded queue ([`MAX_QUEUE_BLOCKS`]). A full queue
//!   drops its oldest block and counts it; the engine tick never waits.
//! - All sources share one [`BlockClock`]/[`Timeline`]. A source block is used
//!   only when its start frame equals the master block; a stale block is
//!   discarded, never replayed. A missing block fades that source to silence.
//! - Sources are mixed sample-wise in `i32` and clamped to `i16`, so a loud
//!   sum saturates instead of wrapping and L/R stay independent.
//! - A root can be added or removed during playback. Removing it stops the
//!   capture and drops its queue; the remaining roots continue. With no roots
//!   the producer still returns silence blocks.
//! - An open failure is a typed error (`MixError`). The initial plan is strict:
//!   if any planned root cannot open, `start` fails instead of silently
//!   publishing a different route. A runtime `add_root` failure is queued and
//!   the existing roots keep playing; when every owned root has failed,
//!   [`AudioProducer::failure`](super::AudioProducer::failure) becomes terminal
//!   so the engine stops a silent publication.
//! - The mixer does not deduplicate. It mixes exactly the blocks its sources
//!   return. Near-simultaneous copies are summed; removing a duplicate is the
//!   job of the capture plan and its verified session roles, not of this mixer.
//!
//! The source adapter owns the real capture. Tests inject fakes through
//! [`CaptureSourceFactory`], so no COM, WASAPI or device is needed.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    sync::{Arc, Mutex},
};

use super::{
    AudioProducer, BLOCK_FRAMES, BLOCK_SAMPLES, CHANNELS, MAX_QUEUE_BLOCKS, SAMPLE_RATE,
    plan::{AudioSessionSnapshot, CapturePlan},
    process_tree::ProcessTree,
    timeline::{
        BlockClock, StampPolicy, TimedBlock, Timeline, align_block, monotonic_clock, monotonic_now,
    },
};

mod open;
pub use open::{PreparedRoot, RootOpenFailure, RootOpener};
use open::{RequestEpochs, SharedEpochs, current_epoch};
mod retire;
pub(crate) use retire::Retirer;

/// A short 2.5 ms ramp. It is applied per source, not across the whole mix, so
/// a start or stop cannot hide a duplicate from another source.
const RAMP_FRAMES: usize = SAMPLE_RATE as usize / 400;

/// Bounded per-root error queue. Opening or reading a root is a rare event, so
/// this only needs to keep enough history for the engine to report it.
const MAX_PENDING_ERRORS: usize = 16;

/// Why a source could not be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenFailure {
    /// The process-loopback client failed to open.
    Capture,
    /// The planned process identity no longer matches its creation time, or no
    /// expected session was supplied.
    IdentityChanged,
    /// A fresh process snapshot could not be produced, so PID reuse cannot be
    /// ruled out.
    SnapshotUnavailable,
}

/// Typed open error returned by a [`CaptureSourceFactory`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceOpenError {
    pub kind: OpenFailure,
    pub detail: String,
}

impl SourceOpenError {
    pub fn capture(detail: impl Into<String>) -> Self {
        Self {
            kind: OpenFailure::Capture,
            detail: detail.into(),
        }
    }

    pub fn identity_changed() -> Self {
        Self {
            kind: OpenFailure::IdentityChanged,
            detail: "Процесс источника сменился до открытия захвата.".into(),
        }
    }

    pub fn snapshot_unavailable(detail: impl Into<String>) -> Self {
        Self {
            kind: OpenFailure::SnapshotUnavailable,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for SourceOpenError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(&self.detail)
    }
}

impl std::error::Error for SourceOpenError {}

/// Typed mixer error the engine can report. It never contains PCM, SDP, tokens
/// or personal data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MixErrorKind {
    /// A required source did not open. The nested reason lets the UI tell a
    /// missing process-loopback route from a reused PID.
    SourceOpen(OpenFailure),
    /// An open source stopped reading.
    SourceRead,
}

/// One typed mixer failure for one root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MixError {
    pub kind: MixErrorKind,
    pub root: u32,
    pub detail: String,
}

impl fmt::Display for MixError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            MixErrorKind::SourceOpen(_) => write!(
                output,
                "Не удалось открыть источник PID {}: {}",
                self.root, self.detail
            ),
            MixErrorKind::SourceRead => write!(
                output,
                "Источник PID {} остановился: {}",
                self.root, self.detail
            ),
        }
    }
}

impl std::error::Error for MixError {}

/// What one planned root currently reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootState {
    Ready,
    Closed,
    Failed,
}

/// Readiness and counters of one root. `dropped` covers whole mixer blocks
/// evicted from this root's queue plus any blocks the source itself reports as
/// dropped; `late` is the subset discarded because their 10 ms slot had already
/// passed. Both are cumulative across a remove/re-add of the same root, and
/// neither value contains audio or personal data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootStatus {
    pub root: u32,
    pub state: RootState,
    /// How many successful captures have been inserted for this root,
    /// including re-adds. Failed opens and stale/rejected prepared captures do
    /// not increment it.
    pub opens: u64,
    pub dropped: u64,
    pub late: u64,
    pub failure: Option<String>,
    /// Typed reason of the current failure, if any.
    pub failure_kind: Option<MixErrorKind>,
}

/// One open process-loopback capture.
///
/// `poll` must be non-blocking: it is called from the engine tick. `now_frame`
/// is the current master block position, so a buffered fake can release only
/// the blocks that are due. The real adapter ignores it and reads its own
/// capture queue.
pub trait CaptureSource: Send {
    fn poll(&mut self, now_frame: u64) -> Option<TimedBlock>;

    /// A terminal read failure, if the capture has one.
    fn failure(&self) -> Option<String>;

    /// Blocks this capture had to drop before the mixer saw them.
    fn dropped(&self) -> u64 {
        0
    }

    /// Stop the capture. Must be idempotent; dropping the source also stops it.
    fn stop(&mut self);
}

/// Opens one capture per planned root. Tests provide a fake factory; the
/// production adapter is [`ProcessLoopbackFactory`].
///
/// `session` is the identity proven for a runtime add. When it is `None`, the
/// factory uses its pre-registered identity for the root. A root with no proven
/// session in either place is `IdentityChanged`; a missing or failing fresh
/// snapshot provider is `SnapshotUnavailable`. The factory must only request
/// that root and must never substitute a whole-device capture.
pub trait CaptureSourceFactory: Send {
    fn open(
        &mut self,
        root: u32,
        clock: BlockClock,
        session: Option<&AudioSessionSnapshot>,
    ) -> Result<Box<dyn CaptureSource>, SourceOpenError>;
}

struct Track {
    source: Option<Box<dyn CaptureSource>>,
    queue: VecDeque<TimedBlock>,
    /// Last sample delivered by this source, used for a per-source fade.
    last: [i16; CHANNELS as usize],
    playing: bool,
    /// Cumulative counters of this root before this open. They keep a
    /// remove/re-add from resetting the public statistics.
    base_dropped: u64,
    base_late: u64,
    queue_dropped: u64,
    late: u64,
    source_dropped: u64,
}

impl Track {
    fn new(source: Box<dyn CaptureSource>, base_dropped: u64, base_late: u64) -> Self {
        Self {
            source: Some(source),
            queue: VecDeque::with_capacity(MAX_QUEUE_BLOCKS),
            last: [0; CHANNELS as usize],
            playing: false,
            base_dropped,
            base_late,
            queue_dropped: 0,
            late: 0,
            source_dropped: 0,
        }
    }

    fn total_dropped(&self) -> u64 {
        self.base_dropped
            .saturating_add(self.queue_dropped)
            .saturating_add(self.source_dropped)
    }

    fn total_late(&self) -> u64 {
        self.base_late.saturating_add(self.late)
    }

    fn refresh_source_dropped(&mut self) {
        self.source_dropped = self.source.as_ref().map_or(0, |source| source.dropped());
    }

    /// Move everything currently available into the bounded queue. The loop is
    /// capped, so a misbehaving source cannot hold the engine tick.
    fn pump(&mut self, now_frame: u64) {
        for _ in 0..MAX_QUEUE_BLOCKS {
            let next = match self.source.as_mut() {
                Some(source) => source.poll(now_frame),
                None => break,
            };
            let Some(mut block) = next else {
                break;
            };
            if !block.is_full_block() {
                self.queue_dropped += 1;
                continue;
            }
            block.start_frame = align_block(block.start_frame);
            if self.queue.len() >= MAX_QUEUE_BLOCKS {
                self.queue.pop_front();
                self.queue_dropped += 1;
            }
            self.queue.push_back(block);
        }
        self.refresh_source_dropped();
    }

    /// Add this source's contribution for `position` into `out`. A block that
    /// starts before the master position is stale: it is counted and dropped,
    /// never replayed. A block that starts later stays queued for its slot.
    fn render(&mut self, position: u64, out: &mut [i32; BLOCK_SAMPLES]) {
        self.pump(position);
        while self
            .queue
            .front()
            .is_some_and(|block| block.start_frame < position)
        {
            self.queue.pop_front();
            self.queue_dropped += 1;
            self.late += 1;
        }
        let block = match self.queue.front() {
            Some(block) if block.start_frame == position => self.queue.pop_front(),
            _ => None,
        };
        match block {
            Some(block) => {
                if self.playing {
                    self.add_block(&block.samples, out);
                } else {
                    self.add_with_fade_in(&block.samples, out);
                }
                self.playing = true;
                let channels = CHANNELS as usize;
                let last_frame = (BLOCK_FRAMES as usize - 1) * channels;
                self.last
                    .copy_from_slice(&block.samples[last_frame..last_frame + channels]);
            }
            None if self.playing => {
                self.add_fade_out(out);
                self.playing = false;
                self.last = [0; CHANNELS as usize];
            }
            None => {}
        }
        self.refresh_source_dropped();
    }

    /// A steady source block must not be attenuated: the fade belongs only to
    /// the first block after a start or resume, never to every 10 ms block.
    fn add_block(&self, input: &[i16], out: &mut [i32; BLOCK_SAMPLES]) {
        for (target, sample) in out.iter_mut().zip(input.iter()) {
            *target += i32::from(*sample);
        }
    }

    fn add_with_fade_in(&self, input: &[i16], out: &mut [i32; BLOCK_SAMPLES]) {
        for frame in 0..BLOCK_FRAMES as usize {
            let step = (frame + 1).min(RAMP_FRAMES) as i32;
            for channel in 0..CHANNELS as usize {
                let index = frame * CHANNELS as usize + channel;
                let sample = i32::from(input[index]);
                let value = if frame < RAMP_FRAMES {
                    let last = i32::from(self.last[channel]);
                    (last * (RAMP_FRAMES as i32 - step) + sample * step) / RAMP_FRAMES as i32
                } else {
                    sample
                };
                out[index] += value;
            }
        }
    }

    fn add_fade_out(&self, out: &mut [i32; BLOCK_SAMPLES]) {
        for frame in 0..RAMP_FRAMES {
            let step = (frame + 1) as i32;
            let remaining = RAMP_FRAMES as i32 - step;
            for channel in 0..CHANNELS as usize {
                let index = frame * CHANNELS as usize + channel;
                out[index] += i32::from(self.last[channel]) * remaining / RAMP_FRAMES as i32;
            }
        }
    }

    /// Hand the source to the stopper thread and return the cumulative
    /// counters. `stop`/join must never run on the audio tick: a broken device
    /// may hold the join for its full timeout.
    fn take_for_retire(&mut self) -> (Option<Box<dyn CaptureSource>>, u64, u64) {
        self.refresh_source_dropped();
        let cleared = self.queue.len() as u64;
        self.queue.clear();
        self.queue_dropped = self.queue_dropped.saturating_add(cleared);
        let dropped = self.total_dropped();
        let late = self.total_late();
        (self.source.take(), dropped, late)
    }

    fn fade_out(&self) -> Option<FadeOut> {
        self.playing.then_some(FadeOut { last: self.last })
    }
}

/// One block of fade-to-silence after a source is removed or fails. It is mixed into the next output block so unlinking a source does not click.
struct FadeOut {
    last: [i16; CHANNELS as usize],
}

impl FadeOut {
    fn add(&self, out: &mut [i32; BLOCK_SAMPLES]) {
        for frame in 0..RAMP_FRAMES {
            let step = (frame + 1) as i32;
            let remaining = RAMP_FRAMES as i32 - step;
            for channel in 0..CHANNELS as usize {
                let index = frame * CHANNELS as usize + channel;
                out[index] += i32::from(self.last[channel]) * remaining / RAMP_FRAMES as i32;
            }
        }
    }
}

/// One `AudioProducer` for the whole monitor mix.
pub struct MultiSourceProducer {
    factory: Arc<Mutex<Box<dyn CaptureSourceFactory>>>,
    epochs: SharedEpochs,
    clock: BlockClock,
    timeline: Timeline,
    tracks: BTreeMap<u32, Track>,
    statuses: BTreeMap<u32, RootStatus>,
    /// Roots requested by the plan or `add_root` that were not removed on
    /// purpose. Unlike `tracks`, this keeps failed roots so `failure()` can tell
    /// "all owned roots failed" from "the user removed every root".
    owned: BTreeSet<u32>,
    retirer: Retirer,
    pending_errors: VecDeque<MixError>,
    fade_outs: Vec<FadeOut>,
}

impl MultiSourceProducer {
    /// Open every root of an approved plan on the real clock. This is strict:
    /// one failed root fails the whole start, so the engine never publishes a
    /// silently different route.
    ///
    /// Roots are opened sequentially, and a process-loopback open can wait for
    /// its bounded readiness timeout (about three seconds per root). An identity
    /// mismatch can additionally stop an already opened capture for up to about
    /// two seconds, so one root can take roughly five seconds. Call this off the
    /// UI and audio threads.
    pub fn start(
        plan: &CapturePlan,
        factory: Box<dyn CaptureSourceFactory>,
    ) -> Result<Self, MixError> {
        let clock = monotonic_clock();
        let mut producer = Self::start_with(plan, factory, clock, 0)?;
        // Sources were opened after the clock origin. Start the output grid at
        // the moment the plan is fully open, so the open time does not become a
        // long silent prefix.
        producer.timeline = Timeline::new(clock.block_at(monotonic_now()));
        Ok(producer)
    }

    /// Test/consumer entry point with an explicit clock and start frame. Tests
    /// drive the timeline themselves; no sleep is involved.
    pub fn start_with(
        plan: &CapturePlan,
        factory: Box<dyn CaptureSourceFactory>,
        clock: BlockClock,
        start_frame: u64,
    ) -> Result<Self, MixError> {
        let mut producer = Self {
            factory: Arc::new(Mutex::new(factory)),
            epochs: Arc::new(Mutex::new(RequestEpochs::default())),
            clock,
            timeline: Timeline::new(start_frame),
            tracks: BTreeMap::new(),
            statuses: BTreeMap::new(),
            owned: BTreeSet::new(),
            retirer: Retirer::new(),
            pending_errors: VecDeque::new(),
            fade_outs: Vec::new(),
        };
        for root in &plan.roots {
            if let Err(error) = producer.open_and_insert(*root, None) {
                producer.stop_all();
                return Err(error);
            }
        }
        Ok(producer)
    }

    /// Start one more root during playback. The already running roots are not
    /// touched. On failure the typed error is returned and also kept for
    /// [`Self::take_error`]; the existing roots keep playing.
    ///
    /// This is the synchronous convenience path: it opens a process-loopback
    /// client and may block for the adapter's bounded readiness timeout (about
    /// three seconds), plus up to about two seconds if an identity mismatch
    /// stops an already opened capture — roughly five seconds worst case. Use
    /// [`Self::opener`] plus [`Self::insert_root`] to do the open on a worker
    /// thread. Never call either open path from the UI thread or
    /// [`AudioProducer::next_block`].
    pub fn add_root(&mut self, root: u32) -> Result<(), MixError> {
        if self.tracks.contains_key(&root) {
            return Ok(());
        }
        self.open_and_insert(root, None)
    }

    /// Identity-aware synchronous add for a root that was not present in the
    /// initial plan. The session lets the production factory prove a fresh PID
    /// without pre-registering it. Still blocks during capture open and possible
    /// stop on identity mismatch (roughly five seconds worst case); use the
    /// opener/insert split from a worker when that matters.
    pub fn add_root_with_session(
        &mut self,
        root: u32,
        session: AudioSessionSnapshot,
    ) -> Result<(), MixError> {
        if self.tracks.contains_key(&root) {
            return Ok(());
        }
        self.open_and_insert(root, Some(&session))
    }

    /// Cloneable handle for opening a root without borrowing the producer.
    /// Worker threads can call [`RootOpener::open`] and send the
    /// [`PreparedRoot`] back to [`Self::insert_root`]. On error, pass the
    /// `MixError` to [`Self::record_open_error`] on the owner thread so the
    /// per-root status and terminal failure state stay accurate.
    pub fn opener(&self) -> RootOpener {
        RootOpener {
            factory: self.factory.clone(),
            epochs: self.epochs.clone(),
            clock: self.clock,
        }
    }

    /// Insert an already opened root. This never calls the factory and never
    /// blocks on COM or a device; it is safe on the owner/audio thread. A
    /// prepared root whose request epoch was invalidated by a removal is
    /// discarded off-thread and ignored.
    pub fn insert_root(&mut self, prepared: PreparedRoot) -> Result<(), MixError> {
        let PreparedRoot {
            root,
            source,
            epoch,
        } = prepared;
        if epoch == u64::MAX || epoch != current_epoch(&self.epochs, root) {
            self.retirer.retire(source);
            return Ok(());
        }
        if self.tracks.contains_key(&root) {
            // The root started through another path first. Do not leak the
            // prepared capture; retire it off the tick.
            self.retirer.retire(source);
            return Ok(());
        }
        let (opens, base_dropped, base_late) = match self.statuses.get(&root) {
            Some(status) => (status.opens.saturating_add(1), status.dropped, status.late),
            None => (1, 0, 0),
        };
        self.owned.insert(root);
        self.statuses.insert(
            root,
            RootStatus {
                root,
                state: RootState::Ready,
                opens,
                dropped: base_dropped,
                late: base_late,
                failure: None,
                failure_kind: None,
            },
        );
        self.tracks
            .insert(root, Track::new(source, base_dropped, base_late));
        Ok(())
    }

    /// Discard a prepared capture without opening anything and without blocking
    /// the caller. Use this when a worker result is not wanted or its request
    /// became stale.
    pub fn discard_prepared(&mut self, prepared: PreparedRoot) {
        self.retirer.retire(prepared.source);
    }

    /// Record an open failure produced by a worker-side [`RootOpener::open`].
    /// A failure whose request epoch was invalidated by a removal is ignored,
    /// so a late worker error cannot re-arm terminal failure. A failure for an
    /// already Ready or Failed root is ignored as stale duplicate work, not
    /// queued as a user-visible error. Otherwise the root stays owned so
    /// `failure()` can become terminal if it was the only root. `opens` counts
    /// successful inserts only; a failed open does not increment it.
    pub fn record_open_error(&mut self, failure: RootOpenFailure) {
        let error = failure.error;
        if failure.epoch == u64::MAX || failure.epoch != current_epoch(&self.epochs, error.root) {
            return;
        }
        if self.tracks.contains_key(&error.root) {
            return;
        }
        if self
            .statuses
            .get(&error.root)
            .is_some_and(|status| status.state == RootState::Failed)
        {
            return;
        }
        let (opens, base_dropped, base_late) = match self.statuses.get(&error.root) {
            Some(status) => (status.opens, status.dropped, status.late),
            None => (0, 0, 0),
        };
        self.owned.insert(error.root);
        self.statuses.insert(
            error.root,
            RootStatus {
                root: error.root,
                state: RootState::Failed,
                opens,
                dropped: base_dropped,
                late: base_late,
                failure: Some(error.detail.clone()),
                failure_kind: Some(error.kind),
            },
        );
        self.push_error(error);
    }

    /// Stop one root, drop its queue and continue with the rest. Returns false
    /// when the root had no active capture. A previously failed root is removed
    /// from the owned set even then, so the terminal/all-failed state can clear;
    /// its status becomes `Closed` and no longer reports the old failure.
    pub fn remove_root(&mut self, root: u32) -> bool {
        self.invalidate_root(root);
        self.owned.remove(&root);
        let Some(track) = self.tracks.remove(&root) else {
            // A root can be owned without a track after its open failed. An
            // explicit removal closes that history instead of leaving it as a
            // terminal failure the user already dismissed.
            if let Some(status) = self.statuses.get_mut(&root) {
                status.state = RootState::Closed;
                status.failure = None;
                status.failure_kind = None;
            }
            if self.tracks.is_empty() {
                self.clear_owned_if_empty();
            }
            return false;
        };
        let (dropped, late) = self.retire_track(track);
        if let Some(status) = self.statuses.get_mut(&root) {
            status.state = RootState::Closed;
            status.dropped = dropped;
            status.late = late;
            status.failure = None;
            status.failure_kind = None;
        }
        if self.tracks.is_empty() {
            // Removing the last healthy root is an intentional empty mix, even
            // if a failed root is still recorded in `statuses`. Do not turn
            // that into a terminal failure, and invalidate every in-flight add.
            self.clear_owned_if_empty();
        }
        true
    }

    fn invalidate_root(&mut self, root: u32) {
        if let Ok(mut epochs) = self.epochs.lock() {
            epochs.invalidate(root);
        }
    }

    fn clear_owned_if_empty(&mut self) {
        self.owned.clear();
        if let Ok(mut epochs) = self.epochs.lock() {
            epochs.clear_all();
        }
    }

    pub fn status(&self, root: u32) -> Option<&RootStatus> {
        self.statuses.get(&root)
    }

    pub fn statuses(&self) -> impl Iterator<Item = &RootStatus> {
        self.statuses.values()
    }

    pub fn roots(&self) -> impl Iterator<Item = u32> + '_ {
        self.tracks.keys().copied()
    }

    /// Cumulative block drops across every root status. The trait-level
    /// [`AudioProducer::dropped`] deliberately does not use this value.
    pub fn root_dropped(&self) -> u64 {
        self.statuses.values().map(|status| status.dropped).sum()
    }

    /// Current master block position. Advanced by one 10 ms block per
    /// [`AudioProducer::next_block`] call.
    pub fn position(&self) -> u64 {
        self.timeline.position()
    }

    pub fn clock(&self) -> BlockClock {
        self.clock
    }

    /// Pop the oldest typed failure (open or read). Runtime failures do not stop
    /// the producer; the engine can report them and keep the remaining roots.
    pub fn take_error(&mut self) -> Option<MixError> {
        self.pending_errors.pop_front()
    }

    fn push_error(&mut self, error: MixError) {
        if self.pending_errors.len() == MAX_PENDING_ERRORS {
            self.pending_errors.pop_front();
        }
        self.pending_errors.push_back(error);
    }

    /// `Some` only when every owned root has failed. Removing roots on purpose
    /// clears the owned set, so an intentionally empty mix stays alive.
    fn terminal_failure(&self) -> Option<MixError> {
        if self.owned.is_empty() {
            return None;
        }
        let mut first = None;
        for root in &self.owned {
            let Some(status) = self.statuses.get(root) else {
                return None;
            };
            if status.state != RootState::Failed {
                return None;
            }
            if first.is_none() {
                first = Some(MixError {
                    kind: status.failure_kind.unwrap_or(MixErrorKind::SourceRead),
                    root: *root,
                    detail: status
                        .failure
                        .clone()
                        .unwrap_or_else(|| "источник остановился".into()),
                });
            }
        }
        first
    }

    fn open_and_insert(
        &mut self,
        root: u32,
        session: Option<&AudioSessionSnapshot>,
    ) -> Result<(), MixError> {
        if self.tracks.contains_key(&root) {
            return Ok(());
        }
        match self.opener().open(root, session) {
            Ok(prepared) => self.insert_root(prepared),
            Err(failure) => {
                let error = failure.error.clone();
                self.record_open_error(failure);
                Err(error)
            }
        }
    }

    fn fail_root(&mut self, root: u32, detail: String) {
        self.invalidate_root(root);
        if let Some(track) = self.tracks.remove(&root) {
            let (dropped, late) = self.retire_track(track);
            if let Some(status) = self.statuses.get_mut(&root) {
                status.state = RootState::Failed;
                status.dropped = dropped;
                status.late = late;
                status.failure = Some(detail.clone());
                status.failure_kind = Some(MixErrorKind::SourceRead);
            }
        }
        self.push_error(MixError {
            kind: MixErrorKind::SourceRead,
            root,
            detail,
        });
    }

    fn retire_track(&mut self, mut track: Track) -> (u64, u64) {
        let fade = track.fade_out();
        let (source, dropped, late) = track.take_for_retire();
        if let Some(fade) = fade {
            self.fade_outs.push(fade);
        }
        if let Some(source) = source {
            self.retirer.retire(source);
        }
        (dropped, late)
    }

    fn stop_all(&mut self) {
        for (_, track) in std::mem::take(&mut self.tracks) {
            self.retire_track(track);
        }
    }
}

impl AudioProducer for MultiSourceProducer {
    /// Always returns one full stereo block. With no active roots the block is
    /// silence, which keeps the publication alive while the monitor has no
    /// audible applications.
    fn next_block(&mut self) -> Option<Vec<i16>> {
        let position = self.timeline.position();
        let mut mixed = [0_i32; BLOCK_SAMPLES];
        let mut failed = Vec::new();
        let Self {
            tracks, statuses, ..
        } = self;
        for (&root, track) in tracks.iter_mut() {
            let failure = track.source.as_ref().and_then(|source| source.failure());
            if let Some(detail) = failure {
                failed.push((root, detail));
                continue;
            }
            track.render(position, &mut mixed);
            if let Some(status) = statuses.get_mut(&root) {
                status.dropped = track.total_dropped();
                status.late = track.total_late();
            }
        }
        for (root, detail) in failed {
            self.fail_root(root, detail);
        }
        for fade in self.fade_outs.drain(..) {
            fade.add(&mut mixed);
        }
        self.timeline.advance();
        Some(
            mixed
                .iter()
                .map(|sample| (*sample).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
                .collect(),
        )
    }

    /// Per-root failures are queued and reported in [`RootStatus`]. Only when
    /// every owned root has failed does this return `Some`, so the engine stops
    /// a silent publication instead of hiding a total capture failure. An
    /// intentionally empty mix (all roots removed) stays alive with silence.
    fn failure(&self) -> Option<String> {
        self.terminal_failure().map(|error| error.to_string())
    }

    /// Whole-mix drops only. Per-root queue drops and stale blocks are exposed
    /// through [`RootStatus`] and [`Self::root_dropped`] instead, so
    /// `ProgramAudio` does not apply a whole-mix ramp for one source's gap.
    /// The mixer itself always returns a complete block with per-source fades.
    fn dropped(&self) -> u64 {
        0
    }
}

impl Drop for MultiSourceProducer {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// Production adapter: one Windows process-loopback capture per root.
///
/// The factory never asks for a whole-device scope. Every open is identity
/// checked against a **fresh** process snapshot twice: before activation and
/// again after the capture is open. A mismatch stops the capture. The expected
/// session may come from [`Self::expect`] (initial plan) or from
/// `session` passed by a runtime add.
///
/// Residual window: `SystemAudio`'s internal retry/reopen after a device change does not rerun `same_process`; this slice is fail-closed at each factory open, with that window documented.
pub struct ProcessLoopbackFactory {
    expected: BTreeMap<u32, AudioSessionSnapshot>,
    provider: Option<Box<dyn FnMut() -> Result<ProcessTree, String> + Send>>,
    opener: Option<Box<dyn FnMut(u32) -> Result<Box<dyn CaptureSource>, SourceOpenError> + Send>>,
}

impl Default for ProcessLoopbackFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessLoopbackFactory {
    pub fn new() -> Self {
        Self {
            expected: BTreeMap::new(),
            provider: None,
            opener: None,
        }
    }

    /// Provide a fresh process snapshot for every open. The callback must
    /// enumerate the process table again; returning a cached tree reopens the
    /// PID-reuse window. Without a provider, `open` fails closed.
    pub fn with_process_tree_provider(
        mut self,
        provider: impl FnMut() -> Result<ProcessTree, String> + Send + 'static,
    ) -> Self {
        self.provider = Some(Box::new(provider));
        self
    }

    /// Require the planned session identity. [`super::enumerator::same_process`]
    /// checks the PID and creation time against the fresh snapshot before the
    /// capture opens.
    pub fn expect(&mut self, session: AudioSessionSnapshot) {
        self.expected.insert(session.pid, session);
    }

    #[cfg(test)]
    pub(crate) fn with_test_opener(
        mut self,
        opener: impl FnMut(u32) -> Result<Box<dyn CaptureSource>, SourceOpenError> + Send + 'static,
    ) -> Self {
        self.opener = Some(Box::new(opener));
        self
    }
}

impl CaptureSourceFactory for ProcessLoopbackFactory {
    fn open(
        &mut self,
        root: u32,
        _clock: BlockClock,
        session: Option<&AudioSessionSnapshot>,
    ) -> Result<Box<dyn CaptureSource>, SourceOpenError> {
        let expected = session
            .cloned()
            .or_else(|| self.expected.get(&root).cloned());
        let Some(session) = expected else {
            return Err(SourceOpenError::identity_changed());
        };
        let Some(provider) = self.provider.as_mut() else {
            return Err(SourceOpenError::snapshot_unavailable(
                "Нет источника свежего снимка процессов.",
            ));
        };
        let tree_before = provider().map_err(SourceOpenError::snapshot_unavailable)?;
        if !super::enumerator::same_process(&session, &tree_before) {
            return Err(SourceOpenError::identity_changed());
        }

        let mut source: Box<dyn CaptureSource> = if let Some(opener) = self.opener.as_mut() {
            opener(root)?
        } else {
            let capture = super::SystemAudio::start(super::CaptureScope::Process { pid: root })
                .map_err(SourceOpenError::capture)?;
            Box::new(ProcessLoopbackSource {
                capture: Some(capture),
                stamp: StampPolicy::new(),
            })
        };

        // The PID can be reused between the pre-check and activation. Check a
        // second fresh snapshot after the capture is open; on mismatch stop it
        // instead of mixing another process.
        let Some(provider) = self.provider.as_mut() else {
            source.stop();
            return Err(SourceOpenError::snapshot_unavailable(
                "Снимок процессов исчез после открытия.",
            ));
        };
        let tree_after = match provider() {
            Ok(tree) => tree,
            Err(error) => {
                source.stop();
                return Err(SourceOpenError::snapshot_unavailable(error));
            }
        };
        if !super::enumerator::same_process(&session, &tree_after) {
            source.stop();
            return Err(SourceOpenError::identity_changed());
        }
        // Persist a session supplied by an identity-aware add so a later bare
        // re-add still has a proven identity to check against.
        self.expected.insert(root, session);
        Ok(source)
    }
}

struct ProcessLoopbackSource {
    capture: Option<super::SystemAudio>,
    stamp: StampPolicy,
}

impl CaptureSource for ProcessLoopbackSource {
    fn poll(&mut self, now_frame: u64) -> Option<TimedBlock> {
        let block = self.capture.as_mut()?.next_block()?;
        // Stamp from the master tick, never from a fresh QPC read: a slow pump
        // would otherwise run ahead of the timeline and stay silent forever.
        let start = self.stamp.stamp(now_frame);
        Some(TimedBlock {
            start_frame: start,
            samples: block,
        })
    }

    fn failure(&self) -> Option<String> {
        self.capture.as_ref().and_then(|capture| capture.failure())
    }

    fn dropped(&self) -> u64 {
        self.capture.as_ref().map_or(0, super::SystemAudio::dropped)
    }

    fn stop(&mut self) {
        // Dropping the `SystemAudio` joins its worker with the existing bounded
        // timeout; the field also makes a second stop a no-op.
        self.capture = None;
    }
}

#[cfg(test)]
mod tests;
