//! Pure common clock for the multi-process monitor mixer.
//!
//! A process-loopback capture reports PCM on its own clock. The mixer must
//! place every source block on one 48 kHz grid, otherwise a late or fast
//! source slowly drifts and either replays old audio or leaves gaps. This
//! module keeps that policy free of OS calls and devices:
//!
//! - [`BlockClock`] converts a monotonic `u64` timestamp (QPC on Windows) to a
//!   48 kHz frame and to the start of the 10 ms block that contains it;
//! - [`Timeline`] advances the master output by exactly [`BLOCK_FRAMES`] per
//!   engine tick, so tests drive time explicitly and never sleep;
//! - [`TimedBlock`] is one captured 10 ms stereo block tagged with its
//!   position on the same grid;
//! - [`StampPolicy`] assigns the next read to the current tick and only spaces
//!   extra reads inside one pump, so a source cannot drift into permanent
//!   silence after a late wake.
//!
//! The real capture adapter starts at one [`BlockClock`] for the whole mixer;
//! individual source reads are stamped from the master tick, not from a fresh
//! QPC read, so the bounded queue cannot run ahead of the timeline. Fakes in
//! tests build [`TimedBlock`]s with explicit positions instead.

use crate::system_audio::{BLOCK_FRAMES, BLOCK_SAMPLES, SAMPLE_RATE};

/// One 10 ms block on the common 48 kHz grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimedBlock {
    /// Master frame at which this block starts. Always a multiple of
    /// [`BLOCK_FRAMES`] when it enters the mixer.
    pub start_frame: u64,
    /// Interleaved stereo i16 samples, normally [`BLOCK_SAMPLES`] long.
    pub samples: Vec<i16>,
}

impl TimedBlock {
    pub fn new(start_frame: u64, samples: Vec<i16>) -> Self {
        Self {
            start_frame: align_block(start_frame),
            samples,
        }
    }

    /// Whether this block is exactly one 10 ms stereo frame.
    pub fn is_full_block(&self) -> bool {
        self.samples.len() == BLOCK_SAMPLES
    }
}

/// Round a frame position down to the start of its 10 ms block.
pub fn align_block(frame: u64) -> u64 {
    frame / BLOCK_FRAMES as u64 * BLOCK_FRAMES as u64
}

/// Map a monotonic timestamp to the common 48 kHz grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockClock {
    origin: u64,
    ticks_per_second: u64,
}

impl BlockClock {
    /// `ticks_per_second` is `QueryPerformanceFrequency` on Windows. A zero
    /// frequency is stored as one so a malformed fake cannot divide by zero.
    pub fn new(origin: u64, ticks_per_second: u64) -> Self {
        Self {
            origin,
            ticks_per_second: ticks_per_second.max(1),
        }
    }

    /// 48 kHz frame since the clock origin. A timestamp before the origin
    /// saturates to zero instead of wrapping to a huge frame.
    pub fn frame_at(&self, timestamp: u64) -> u64 {
        let elapsed = timestamp.saturating_sub(self.origin);
        elapsed.saturating_mul(SAMPLE_RATE as u64) / self.ticks_per_second
    }

    /// Start of the 10 ms block that contains `timestamp`.
    pub fn block_at(&self, timestamp: u64) -> u64 {
        align_block(self.frame_at(timestamp))
    }
}

/// The master output grid. One call to [`Self::advance`] is exactly one 10 ms
/// engine tick; the value returned is the block that must leave now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timeline {
    next_frame: u64,
}

impl Timeline {
    pub fn new(start_frame: u64) -> Self {
        Self {
            next_frame: align_block(start_frame),
        }
    }

    pub fn position(&self) -> u64 {
        self.next_frame
    }

    pub fn block_index(&self) -> u64 {
        self.next_frame / BLOCK_FRAMES as u64
    }

    /// Return the current position and move to the next 10 ms slot. The grid
    /// never depends on wall-clock jitter, so a late engine tick cannot make
    /// the stream drift.
    pub fn advance(&mut self) -> u64 {
        let current = self.next_frame;
        self.next_frame = self.next_frame.saturating_add(BLOCK_FRAMES as u64);
        current
    }
}

/// Assign a start frame to every block a source returns.
///
/// The first read of a pump uses the master tick (`now_frame`) instead of a
/// fresh clock read. If one pump drains several blocks, the next ones are
/// placed sequentially after it. When the master moved past that sequence (a
/// late wake or a stalled source), the next read jumps to the current tick
/// instead of staying behind forever.
///
/// A multi-block pump can leave a bounded lookahead of at most
/// `MAX_QUEUE_BLOCKS` slots (about 60 ms): the mixer's pump caps how many
/// blocks can receive a stamp in one tick. The lookahead does not grow across
/// ticks; once the master reaches or passes it, [`Self::stamp`] re-syncs to
/// `now`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StampPolicy {
    next_frame: Option<u64>,
}

impl StampPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// Position for one block read at `now_frame` (the current master tick).
    pub fn stamp(&mut self, now_frame: u64) -> u64 {
        let now = align_block(now_frame);
        let start = self.next_frame.map_or(now, |next| next.max(now));
        self.next_frame = Some(start.saturating_add(BLOCK_FRAMES as u64));
        start
    }

    /// Forget the sequence, e.g. after a source restart.
    pub fn reset(&mut self) {
        self.next_frame = None;
    }
}

/// A monotonic `u64` tick. QPC on Windows; a process-local monotonic fallback
/// elsewhere so the crate still compiles for tests on other platforms.
pub fn monotonic_now() -> u64 {
    platform::now()
}

/// Ticks per second of [`monotonic_now`]. QPC frequency on Windows.
pub fn monotonic_frequency() -> u64 {
    platform::frequency()
}

/// One clock for the whole mixer. Capture adapters stamp their packets with it.
pub fn monotonic_clock() -> BlockClock {
    BlockClock::new(monotonic_now(), monotonic_frequency())
}

#[cfg(windows)]
mod platform {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

    pub(super) fn now() -> u64 {
        let mut counter = 0_i64;
        // QPC is always available on supported Windows versions.
        let _ = unsafe { QueryPerformanceCounter(&mut counter) };
        counter.max(0) as u64
    }

    pub(super) fn frequency() -> u64 {
        let mut frequency = 0_i64;
        let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
        frequency.max(1) as u64
    }
}

#[cfg(not(windows))]
mod platform {
    use std::{sync::OnceLock, time::Instant};

    fn start() -> Instant {
        static START: OnceLock<Instant> = OnceLock::new();
        *START.get_or_init(Instant::now)
    }

    pub(super) fn now() -> u64 {
        // `Instant` is monotonic; the raw value is only used locally.
        start().elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
    }

    pub(super) fn frequency() -> u64 {
        1_000_000_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timestamp_maps_to_a_48k_block_start() {
        // 48 kHz QPC-like clock: one tick is one frame.
        let clock = BlockClock::new(1_000, 48_000);
        assert_eq!(clock.frame_at(1_000), 0);
        assert_eq!(clock.frame_at(1_479), 479);
        assert_eq!(clock.block_at(1_479), 0);
        assert_eq!(clock.block_at(1_480), 480);
        assert_eq!(clock.block_at(2_000), 960);
    }

    #[test]
    fn a_timestamp_before_the_origin_saturates_to_zero() {
        let clock = BlockClock::new(10_000, 10_000_000);
        assert_eq!(clock.frame_at(0), 0);
        assert_eq!(clock.block_at(9_999), 0);
    }

    #[test]
    fn the_clock_handles_a_real_qpc_frequency_and_odd_ticks() {
        // 10 MHz is the usual QPC frequency on Windows.
        let clock = BlockClock::new(0, 10_000_000);
        assert_eq!(clock.frame_at(10_000_000), 48_000);
        assert_eq!(clock.block_at(10_000_000), 48_000);
        // 5 ms is 24_000 frames, exactly an integer number of blocks.
        assert_eq!(clock.block_at(5_000_000), 24_000);
        // Half a block rounds down to the block that contains it.
        assert_eq!(clock.block_at(5_000_000 + 2_500_000), 36_000);
    }

    #[test]
    fn the_timeline_advances_exactly_one_10ms_block_per_tick() {
        let mut timeline = Timeline::new(123);
        assert_eq!(
            timeline.position(),
            0,
            "a start inside block 0 is aligned down"
        );
        assert_eq!(timeline.block_index(), 0);
        assert_eq!(timeline.advance(), 0);
        assert_eq!(timeline.advance(), 480);
        assert_eq!(timeline.advance(), 960);
        assert_eq!(timeline.position(), 1_440);
        assert_eq!(timeline.block_index(), 3);
    }

    #[test]
    fn a_timed_block_aligns_its_start_and_checks_the_length() {
        let block = TimedBlock::new(700, vec![0; BLOCK_SAMPLES]);
        assert_eq!(block.start_frame, 480);
        assert!(block.is_full_block());

        let short = TimedBlock::new(0, vec![0; 10]);
        assert!(!short.is_full_block());
    }

    #[test]
    fn the_stamp_policy_starts_at_the_current_tick_and_advances_within_one_pump() {
        let mut policy = StampPolicy::new();
        assert_eq!(policy.stamp(0), 0);
        assert_eq!(policy.stamp(0), 480);
        assert_eq!(policy.stamp(0), 960);
    }

    #[test]
    fn the_first_pull_after_a_late_start_uses_the_current_tick() {
        let mut policy = StampPolicy::new();
        assert_eq!(policy.stamp(7 * 480), 7 * 480);
        assert_eq!(policy.stamp(7 * 480), 8 * 480);
        assert_eq!(policy.stamp(7 * 480), 9 * 480);
    }

    #[test]
    fn a_late_pump_jumps_to_the_current_tick_instead_of_drifting_into_silence() {
        let mut policy = StampPolicy::new();
        assert_eq!(policy.stamp(0), 0);
        assert_eq!(policy.stamp(0), 480);
        // The engine woke seven blocks later. A sequence that kept counting
        // from 960 would stay behind forever; the next real block must use the
        // current master tick.
        assert_eq!(policy.stamp(7 * 480), 7 * 480);
        assert_eq!(policy.stamp(7 * 480), 8 * 480);
    }

    #[test]
    fn a_multi_block_burst_has_a_bounded_lead_and_resyncs_after_the_master() {
        use crate::system_audio::MAX_QUEUE_BLOCKS;

        let mut policy = StampPolicy::new();
        assert_eq!(policy.stamp(0), 0);
        for _ in 1..MAX_QUEUE_BLOCKS {
            policy.stamp(0);
        }
        let lead_end = policy.next_frame.expect("the burst set a sequence");
        assert_eq!(
            lead_end,
            MAX_QUEUE_BLOCKS as u64 * 480,
            "the lead is capped by the mixer's pump size"
        );
        assert_eq!(
            policy.stamp(lead_end + 480),
            lead_end + 480,
            "the next read re-syncs to the master instead of staying behind"
        );
    }

    #[test]
    fn resetting_the_stamp_policy_restarts_at_the_next_master_tick() {
        let mut policy = StampPolicy::new();
        assert_eq!(policy.stamp(480), 480);
        policy.reset();
        assert_eq!(policy.stamp(960), 960);
    }
}
