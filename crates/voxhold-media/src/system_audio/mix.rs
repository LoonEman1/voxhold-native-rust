//! Multi-process monitor mixer core.
//!
//! The monitor scope captures one process-loopback client per safe root from a
//! [`CapturePlan`](super::plan::CapturePlan) and mixes them into the one stereo
//! 48 kHz track the publisher engine already consumes. This module is the
//! mixer core only: it is not wired into `publisher::engine.rs`, and it never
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
//!   publishing a different route. A runtime `add_root` failure is reported and
//!   the existing roots keep playing.
//!
//! The source adapter owns the real capture. Tests inject fakes through
//! [`CaptureSourceFactory`], so no COM, WASAPI or device is needed.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
};

use super::{
    AudioProducer, BLOCK_FRAMES, BLOCK_SAMPLES, CHANNELS, MAX_QUEUE_BLOCKS, SAMPLE_RATE,
    plan::CapturePlan,
    process_tree::{ProcessIdentity, ProcessTree},
    timeline::{BlockClock, TimedBlock, Timeline, align_block, monotonic_clock, monotonic_now},
};

/// A short 2.5 ms ramp. It is applied per source, not across the whole mix, so
/// a start or stop cannot hide a duplicate from another source.
const RAMP_FRAMES: usize = SAMPLE_RATE as usize / 400;

/// Why a source could not be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenFailure {
    /// The process-loopback client failed to open.
    Capture,
    /// The planned process identity no longer matches its creation time.
    IdentityChanged,
    /// The host does not offer the required process-loopback route.
    Unsupported,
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

    pub fn unsupported(detail: impl Into<String>) -> Self {
        Self {
            kind: OpenFailure::Unsupported,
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
    /// A required source did not open.
    SourceOpen,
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
            MixErrorKind::SourceOpen => write!(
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
/// passed. Neither value contains audio or personal data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootStatus {
    pub root: u32,
    pub state: RootState,
    pub dropped: u64,
    pub late: u64,
    pub failure: Option<String>,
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
/// The factory is the place to revalidate the planned process identity (PID
/// plus creation time) before opening. It must only request the root it was
/// given and must never substitute a whole-device capture.
pub trait CaptureSourceFactory: Send {
    fn open(
        &mut self,
        root: u32,
        clock: BlockClock,
    ) -> Result<Box<dyn CaptureSource>, SourceOpenError>;
}

struct Track {
    source: Box<dyn CaptureSource>,
    queue: VecDeque<TimedBlock>,
    /// Last sample delivered by this source, used for a per-source fade.
    last: [i16; CHANNELS as usize],
    playing: bool,
    queue_dropped: u64,
    late: u64,
    source_dropped: u64,
}

impl Track {
    fn new(source: Box<dyn CaptureSource>) -> Self {
        Self {
            source,
            queue: VecDeque::with_capacity(MAX_QUEUE_BLOCKS),
            last: [0; CHANNELS as usize],
            playing: false,
            queue_dropped: 0,
            late: 0,
            source_dropped: 0,
        }
    }

    fn total_dropped(&self) -> u64 {
        self.queue_dropped.saturating_add(self.source_dropped)
    }

    /// Move everything currently available into the bounded queue. The loop is
    /// capped, so a misbehaving source cannot hold the engine tick.
    fn pump(&mut self, now_frame: u64) {
        for _ in 0..MAX_QUEUE_BLOCKS {
            let Some(mut block) = self.source.poll(now_frame) else {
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
        self.source_dropped = self.source.dropped();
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
                self.add_with_fade_in(&block.samples, out);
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
        self.source_dropped = self.source.dropped();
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

    fn close(&mut self) {
        // Read the source counter before `stop` drops the capture adapter.
        let source_dropped = self.source.dropped();
        self.source.stop();
        let cleared = self.queue.len() as u64;
        self.queue.clear();
        self.queue_dropped = self.queue_dropped.saturating_add(cleared);
        self.source_dropped = source_dropped;
    }
}

/// One `AudioProducer` for the whole monitor mix.
pub struct MultiSourceProducer {
    factory: Box<dyn CaptureSourceFactory>,
    clock: BlockClock,
    timeline: Timeline,
    tracks: BTreeMap<u32, Track>,
    statuses: BTreeMap<u32, RootStatus>,
    pending_error: Option<MixError>,
}

impl MultiSourceProducer {
    /// Open every root of an approved plan on the real clock. This is strict:
    /// one failed root fails the whole start, so the engine never publishes a
    /// silently different route.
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
            factory,
            clock,
            timeline: Timeline::new(start_frame),
            tracks: BTreeMap::new(),
            statuses: BTreeMap::new(),
            pending_error: None,
        };
        for root in &plan.roots {
            if let Err(error) = producer.add_root_inner(*root) {
                producer.stop_all();
                return Err(error);
            }
        }
        Ok(producer)
    }

    /// Start one more root during playback. The already running roots are not
    /// touched. On failure the typed error is returned and also kept for
    /// [`Self::take_error`]; the existing roots keep playing.
    pub fn add_root(&mut self, root: u32) -> Result<(), MixError> {
        self.add_root_inner(root)
    }

    /// Stop one root, drop its queue and continue with the rest. Returns false
    /// when the root was not active.
    pub fn remove_root(&mut self, root: u32) -> bool {
        let Some(mut track) = self.tracks.remove(&root) else {
            return false;
        };
        track.close();
        if let Some(status) = self.statuses.get_mut(&root) {
            status.state = RootState::Closed;
            status.dropped = track.total_dropped();
            status.late = track.late;
            status.failure = None;
        }
        true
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

    /// Current master block position. Advanced by one 10 ms block per
    /// [`AudioProducer::next_block`] call.
    pub fn position(&self) -> u64 {
        self.timeline.position()
    }

    pub fn clock(&self) -> BlockClock {
        self.clock
    }

    /// The last typed failure (open or read). Runtime failures do not stop the
    /// producer; the engine can report this and keep the remaining roots.
    pub fn take_error(&mut self) -> Option<MixError> {
        self.pending_error.take()
    }

    pub fn last_error(&self) -> Option<&MixError> {
        self.pending_error.as_ref()
    }

    fn add_root_inner(&mut self, root: u32) -> Result<(), MixError> {
        if self.tracks.contains_key(&root) {
            return Ok(());
        }
        match self.factory.open(root, self.clock) {
            Ok(source) => {
                self.statuses.insert(
                    root,
                    RootStatus {
                        root,
                        state: RootState::Ready,
                        dropped: 0,
                        late: 0,
                        failure: None,
                    },
                );
                self.tracks.insert(root, Track::new(source));
                Ok(())
            }
            Err(error) => {
                let detail = error.detail;
                self.statuses.insert(
                    root,
                    RootStatus {
                        root,
                        state: RootState::Failed,
                        dropped: 0,
                        late: 0,
                        failure: Some(detail.clone()),
                    },
                );
                let failure = MixError {
                    kind: MixErrorKind::SourceOpen,
                    root,
                    detail,
                };
                self.pending_error = Some(failure.clone());
                Err(failure)
            }
        }
    }

    fn fail_root(&mut self, root: u32, detail: String) {
        if let Some(mut track) = self.tracks.remove(&root) {
            track.close();
            if let Some(status) = self.statuses.get_mut(&root) {
                status.state = RootState::Failed;
                status.dropped = track.total_dropped();
                status.late = track.late;
                status.failure = Some(detail.clone());
            }
        }
        self.pending_error = Some(MixError {
            kind: MixErrorKind::SourceRead,
            root,
            detail,
        });
    }

    fn stop_all(&mut self) {
        for track in self.tracks.values_mut() {
            track.close();
        }
        self.tracks.clear();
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
            if let Some(detail) = track.source.failure() {
                failed.push((root, detail));
                continue;
            }
            track.render(position, &mut mixed);
            if let Some(status) = statuses.get_mut(&root) {
                status.dropped = track.total_dropped();
                status.late = track.late;
            }
        }
        for (root, detail) in failed {
            self.fail_root(root, detail);
        }
        self.timeline.advance();
        Some(
            mixed
                .iter()
                .map(|sample| (*sample).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
                .collect(),
        )
    }

    /// A per-root failure must not turn the whole monitor track into silence;
    /// it is reported through [`Self::take_error`] and the root status instead.
    fn failure(&self) -> Option<String> {
        None
    }

    fn dropped(&self) -> u64 {
        self.statuses.values().map(|status| status.dropped).sum()
    }
}

impl Drop for MultiSourceProducer {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// Production adapter: one Windows process-loopback capture per root.
///
/// The factory never asks for a whole-device scope. `expect` lets the next
/// slice carry the planned `pid + creation_time` identity from the session
/// snapshot; `open` rejects a reused PID before starting the capture.
pub struct ProcessLoopbackFactory {
    expected: BTreeMap<u32, ProcessIdentity>,
    tree: Option<ProcessTree>,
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
            tree: None,
        }
    }

    /// Provide the process snapshot the capture opens against. Without it an
    /// expected identity cannot be proven and `open` rejects the root.
    pub fn with_process_tree(mut self, tree: ProcessTree) -> Self {
        self.tree = Some(tree);
        self
    }

    /// Require the planned process identity. A bare PID is not enough because
    /// Windows reuses PIDs after the process exits.
    pub fn expect(&mut self, identity: ProcessIdentity) {
        self.expected.insert(identity.pid, identity);
    }
}

impl CaptureSourceFactory for ProcessLoopbackFactory {
    fn open(
        &mut self,
        root: u32,
        clock: BlockClock,
    ) -> Result<Box<dyn CaptureSource>, SourceOpenError> {
        if let Some(expected) = self.expected.get(&root) {
            let same = expected.creation_time.is_some()
                && self
                    .tree
                    .as_ref()
                    .and_then(|tree| tree.node(root))
                    .is_some_and(|node| node.creation_time == expected.creation_time);
            if !same {
                return Err(SourceOpenError::identity_changed());
            }
        }
        let capture = super::SystemAudio::start(super::CaptureScope::Process { pid: root })
            .map_err(SourceOpenError::capture)?;
        Ok(Box::new(ProcessLoopbackSource {
            capture: Some(capture),
            clock,
            next_frame: None,
        }))
    }
}

struct ProcessLoopbackSource {
    capture: Option<super::SystemAudio>,
    clock: BlockClock,
    next_frame: Option<u64>,
}

impl CaptureSource for ProcessLoopbackSource {
    fn poll(&mut self, _now_frame: u64) -> Option<TimedBlock> {
        let block = self.capture.as_mut()?.next_block()?;
        let now = self.clock.block_at(monotonic_now());
        // Keep one reading per tick even when the capture queue delivers two
        // blocks in one wake; a late block would be stale anyway.
        let start = match self.next_frame {
            Some(next) => now.max(next),
            None => now,
        };
        self.next_frame = Some(start.saturating_add(BLOCK_FRAMES as u64));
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
