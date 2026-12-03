//! Fakes for the multi-process mixer core. No WASAPI, COM or device is used;
//! the test clock is the explicit `Timeline` driven by `next_block`.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, mpsc, mpsc::Sender},
    thread::{self, ThreadId},
    time::Duration,
};

use super::*;
use crate::system_audio::{
    BLOCK_FRAMES, BLOCK_SAMPLES, SAMPLE_RATE,
    timeline::{BlockClock, TimedBlock},
};

type SharedConfig = Arc<Mutex<FakeConfig>>;
type Log = Arc<Mutex<Vec<u32>>>;

#[derive(Clone)]
struct Packet {
    /// Master frame at which the fake releases the packet to the mixer.
    available_at: u64,
    start_frame: u64,
    samples: Vec<i16>,
}

#[derive(Clone)]
struct ReadFailure {
    after_polls: usize,
    detail: String,
}

#[derive(Clone, Copy, Debug)]
struct StopEvent {
    root: u32,
    thread: ThreadId,
}

#[derive(Default)]
struct FakeConfig {
    scripts: BTreeMap<u32, Vec<Packet>>,
    failures: BTreeMap<u32, String>,
    read_failures: BTreeMap<u32, ReadFailure>,
    stop_events: Option<Sender<StopEvent>>,
}

struct FakeSource {
    packets: VecDeque<Packet>,
    polls: usize,
    read_failure: Option<ReadFailure>,
    stopped: bool,
    root: u32,
    stop_log: Log,
    stop_events: Option<Sender<StopEvent>>,
}

impl CaptureSource for FakeSource {
    fn poll(&mut self, now_frame: u64) -> Option<TimedBlock> {
        if self.stopped {
            return None;
        }
        self.polls += 1;
        match self.packets.front() {
            Some(packet) if packet.available_at <= now_frame => {
                let packet = self.packets.pop_front().expect("checked front");
                Some(TimedBlock {
                    start_frame: packet.start_frame,
                    samples: packet.samples,
                })
            }
            _ => None,
        }
    }

    fn failure(&self) -> Option<String> {
        self.read_failure
            .as_ref()
            .filter(|failure| self.polls >= failure.after_polls)
            .map(|failure| failure.detail.clone())
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.stop_log.lock().expect("stop log").push(self.root);
            if let Some(sender) = &self.stop_events {
                let _ = sender.send(StopEvent {
                    root: self.root,
                    thread: thread::current().id(),
                });
            }
        }
    }
}

struct FakeFactory {
    config: SharedConfig,
    opened: Log,
    stopped: Log,
}

impl CaptureSourceFactory for FakeFactory {
    fn open(
        &mut self,
        root: u32,
        _clock: BlockClock,
    ) -> Result<Box<dyn CaptureSource>, SourceOpenError> {
        self.opened.lock().expect("open log").push(root);
        let mut config = self.config.lock().expect("fake config");
        if let Some(detail) = config.failures.get(&root).cloned() {
            return Err(SourceOpenError::capture(detail));
        }
        let packets = config.scripts.remove(&root).unwrap_or_default();
        let read_failure = config.read_failures.get(&root).cloned();
        let stop_events = config.stop_events.clone();
        Ok(Box::new(FakeSource {
            packets: packets.into(),
            polls: 0,
            read_failure,
            stopped: false,
            root,
            stop_log: self.stopped.clone(),
            stop_events,
        }))
    }
}

fn plan(roots: &[u32]) -> CapturePlan {
    CapturePlan {
        roots: roots.to_vec(),
        ..CapturePlan::default()
    }
}

fn start(
    roots: &[u32],
    config: &SharedConfig,
    opened: &Log,
    stopped: &Log,
) -> Result<MultiSourceProducer, MixError> {
    let factory = Box::new(FakeFactory {
        config: config.clone(),
        opened: opened.clone(),
        stopped: stopped.clone(),
    });
    MultiSourceProducer::start_with(&plan(roots), factory, BlockClock::new(0, 48_000), 0)
}

fn wait_for_stop(receiver: &mpsc::Receiver<StopEvent>, root: u32) -> ThreadId {
    for _ in 0..8 {
        let event = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("the retire thread must stop the source");
        if event.root == root {
            return event.thread;
        }
    }
    panic!("root {root} was not stopped");
}

fn constant_block(left: i16, right: i16) -> Vec<i16> {
    [left, right].repeat(BLOCK_SAMPLES / 2)
}

fn constant_packets(start_frame: u64, count: usize, left: i16, right: i16) -> Vec<Packet> {
    (0..count)
        .map(|index| {
            let start = start_frame + index as u64 * BLOCK_FRAMES as u64;
            Packet {
                available_at: start,
                start_frame: start,
                samples: constant_block(left, right),
            }
        })
        .collect()
}

fn tone_block(start_frame: u64, frequency: f64, left: f64, right: f64) -> Vec<i16> {
    let mut out = Vec::with_capacity(BLOCK_SAMPLES);
    for frame in 0..BLOCK_FRAMES as u64 {
        let position = start_frame + frame;
        let phase = std::f64::consts::TAU * frequency * position as f64 / f64::from(SAMPLE_RATE);
        let value = phase.sin();
        out.push((value * left * 32_767.0).round() as i16);
        out.push((value * right * 32_767.0).round() as i16);
    }
    out
}

fn tone_packets(
    start_frame: u64,
    count: usize,
    frequency: f64,
    left: f64,
    right: f64,
) -> Vec<Packet> {
    (0..count)
        .map(|index| {
            let start = start_frame + index as u64 * BLOCK_FRAMES as u64;
            Packet {
                available_at: start,
                start_frame: start,
                samples: tone_block(start, frequency, left, right),
            }
        })
        .collect()
}

fn render_left(producer: &mut MultiSourceProducer, blocks: usize) -> Vec<i16> {
    let mut mono = Vec::with_capacity(blocks * BLOCK_FRAMES as usize);
    for _ in 0..blocks {
        let block = producer.next_block().expect("the mixer stays alive");
        assert_eq!(block.len(), BLOCK_SAMPLES);
        mono.extend(block.chunks_exact(2).map(|stereo| stereo[0]));
    }
    mono
}

#[test]
fn two_fake_tones_mix_without_crossing_channels() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, tone_packets(0, 3, 440.0, 0.3, 0.0));
        config
            .scripts
            .insert(2, tone_packets(0, 3, 660.0, 0.0, 0.3));
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");

    let left = tone_block(0, 440.0, 0.3, 0.0);
    let right = tone_block(0, 660.0, 0.0, 0.3);
    let mixed = producer.next_block().expect("block");
    assert_eq!(mixed.len(), BLOCK_SAMPLES);
    for frame in RAMP_FRAMES..BLOCK_FRAMES as usize {
        assert_eq!(mixed[frame * 2], left[frame * 2], "left at frame {frame}");
        assert_eq!(
            mixed[frame * 2 + 1],
            right[frame * 2 + 1],
            "right at frame {frame}"
        );
    }
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(producer.status(1).expect("root 1").state, RootState::Ready);
}

#[test]
fn two_sources_on_the_same_channel_are_added_sample_wise() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 3, 1_000, -1_000));
        config.scripts.insert(2, constant_packets(0, 3, 500, -500));
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let mixed = producer.next_block().expect("block");
    assert_eq!(mixed[(RAMP_FRAMES + 1) * 2], 1_500);
    assert_eq!(mixed[(RAMP_FRAMES + 1) * 2 + 1], -1_500);
}

#[test]
fn an_early_block_waits_for_its_tick_and_is_not_played_ahead() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.scripts.insert(1, constant_packets(0, 5, 0, 0));
        config.scripts.insert(
            2,
            vec![
                Packet {
                    // Available immediately, but its slot is 20 ms later.
                    available_at: 0,
                    start_frame: 960,
                    samples: constant_block(0, 500),
                },
                Packet {
                    available_at: 1_440,
                    start_frame: 1_440,
                    samples: constant_block(0, 500),
                },
            ],
        );
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let first = producer.next_block().expect("tick 0");
    let second = producer.next_block().expect("tick 1");
    assert!(first.iter().all(|sample| *sample == 0));
    assert!(
        second.iter().all(|sample| *sample == 0),
        "the early block must stay queued, not play at tick 1"
    );

    let third = producer.next_block().expect("tick 2");
    assert_eq!(third[(RAMP_FRAMES + 1) * 2 + 1], 500);
    assert_eq!(producer.status(2).expect("root 2").late, 0);
}

#[test]
fn a_short_block_is_dropped_and_counted_instead_of_panicking() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.scripts.insert(
            1,
            vec![
                Packet {
                    available_at: 0,
                    start_frame: 0,
                    samples: vec![7; 10],
                },
                Packet {
                    available_at: 480,
                    start_frame: 480,
                    samples: constant_block(1_000, 1_000),
                },
            ],
        );
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    let first = producer.next_block().expect("tick 0");
    assert!(
        first.iter().all(|sample| *sample == 0),
        "a short block is not padded or mixed"
    );
    assert_eq!(producer.status(1).expect("root 1").dropped, 1);

    let second = producer.next_block().expect("tick 1");
    assert_eq!(second[(RAMP_FRAMES + 1) * 2], 1_000);
}

#[test]
fn a_steady_source_is_not_faded_on_later_blocks() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 3, 1_000, -1_000));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0 fades in");
    let second = producer.next_block().expect("tick 1");
    for frame in 0..BLOCK_FRAMES as usize {
        assert_eq!(
            second[frame * 2],
            1_000,
            "the second block must keep its L sample at frame {frame}"
        );
        assert_eq!(
            second[frame * 2 + 1],
            -1_000,
            "the second block must keep its R sample at frame {frame}"
        );
    }
}

#[test]
fn a_hot_sum_saturates_instead_of_wrapping() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 3, 30_000, -30_000));
        config
            .scripts
            .insert(2, constant_packets(0, 3, 30_000, -30_000));
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let mixed = producer.next_block().expect("block");
    assert_eq!(mixed[(RAMP_FRAMES + 1) * 2], i16::MAX);
    assert_eq!(mixed[(RAMP_FRAMES + 1) * 2 + 1], i16::MIN);
}

#[test]
fn a_stale_source_block_is_counted_and_never_replayed() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.scripts.insert(1, constant_packets(0, 6, 0, 0));
        config.scripts.insert(
            2,
            vec![
                // This block belonged to tick 0 but only became available at
                // tick 2. It must be dropped, not played late.
                Packet {
                    available_at: 960,
                    start_frame: 0,
                    samples: constant_block(20_000, 20_000),
                },
                Packet {
                    available_at: 960,
                    start_frame: 960,
                    samples: constant_block(0, 0),
                },
            ],
        );
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");

    let first = producer.next_block().expect("tick 0");
    let second = producer.next_block().expect("tick 1");
    let third = producer.next_block().expect("tick 2");
    assert!(first.iter().all(|sample| *sample == 0));
    assert!(second.iter().all(|sample| *sample == 0));
    assert!(
        third.iter().all(|sample| *sample == 0),
        "the stale loud block must not be replayed"
    );

    let status = producer.status(2).expect("root 2");
    assert_eq!(status.late, 1, "one stale block was discarded");
    assert!(status.dropped >= 1);
    assert_eq!(
        producer.dropped(),
        0,
        "per-root drops must not trigger a whole-mix ramp"
    );
    assert_eq!(producer.root_dropped(), status.dropped);

    let fourth = producer.next_block().expect("tick 3");
    assert!(fourth.iter().all(|sample| *sample == 0));
    assert_eq!(
        producer.status(2).expect("root 2").late,
        1,
        "a dropped block is not replayed on a later tick"
    );
}

#[test]
fn a_missing_mid_play_block_fades_out_and_then_stays_silent() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        let mut packets = constant_packets(0, 2, 1_000, -1_000);
        // Skip the block at 960 frames: the source has a one-block gap.
        packets.extend(constant_packets(1_440, 2, 1_000, -1_000));
        config.scripts.insert(1, packets);
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");
    producer.next_block().expect("tick 1");

    let gap = producer.next_block().expect("tick 2");
    assert!(gap[0] != 0, "the gap starts with a short fade, not a click");
    assert_eq!(
        gap[RAMP_FRAMES * 2],
        0,
        "the fade reaches silence at 2.5 ms"
    );
    assert!(
        gap[RAMP_FRAMES * 2..].iter().all(|sample| *sample == 0),
        "no stale sample survives the fade"
    );

    let resumed = producer.next_block().expect("tick 3");
    assert!(
        resumed[0] != 1_000,
        "a resumed source fades in instead of stepping to full level"
    );
    assert_eq!(
        resumed[(RAMP_FRAMES + 1) * 2],
        1_000,
        "the source resumes on its real block"
    );
    assert_eq!(producer.status(1).expect("root 1").late, 0);
}

#[test]
fn a_full_queue_drops_the_oldest_block_and_counts_it() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        let mut packets = constant_packets(0, 10, 1_000, -1_000);
        // A source that hands over ten blocks at once must not grow the queue
        // without bound.
        for packet in &mut packets {
            packet.available_at = 0;
        }
        config.scripts.insert(1, packets);
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");

    let first = producer.next_block().expect("tick 0");
    assert_eq!(first[(RAMP_FRAMES + 1) * 2], 1_000);
    assert_eq!(producer.status(1).expect("status").dropped, 0);

    let second = producer.next_block().expect("tick 1");
    assert!(
        second[RAMP_FRAMES * 2..].iter().all(|sample| *sample == 0),
        "the current slot was dropped, so the source fades and stays silent"
    );
    let status = producer.status(1).expect("status");
    assert_eq!(
        status.dropped, 3,
        "the three blocks that did not fit were evicted"
    );
    assert_eq!(status.late, 0, "overflow is not a stale-slot discard");
    assert_eq!(
        producer.dropped(),
        0,
        "per-root overflow is not a whole-mix gap"
    );
    assert_eq!(producer.root_dropped(), 3);
}

#[test]
fn a_per_root_overflow_does_not_ramp_the_other_source() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, -1_000));
        let mut flooded = constant_packets(0, 10, 0, 500);
        for packet in &mut flooded {
            packet.available_at = 0;
        }
        config.scripts.insert(2, flooded);
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");
    let second = producer.next_block().expect("tick 1");
    // Root 2 overflowed and faded out. Root 1 must keep its exact level with no
    // whole-mix ramp triggered by root 2's drop counter.
    assert_eq!(second[(RAMP_FRAMES + 1) * 2], 1_000);
    assert_eq!(second[(RAMP_FRAMES + 1) * 2 + 1], -1_000);
    assert!(producer.root_dropped() > 0);
    assert_eq!(producer.dropped(), 0);
}

#[test]
fn roots_can_be_added_and_removed_during_playback() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    let (stop_tx, stop_rx) = mpsc::channel();
    {
        let mut config = config.lock().expect("config");
        config.stop_events = Some(stop_tx);
        config
            .scripts
            .insert(1, constant_packets(0, 12, 1_000, -1_000));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");
    producer.next_block().expect("tick 1");
    producer.next_block().expect("tick 2");
    assert_eq!(producer.position(), 1_440);

    {
        let mut config = config.lock().expect("config");
        // The late source starts at the current master position.
        config
            .scripts
            .insert(2, constant_packets(1_440, 12, 0, 500));
    }
    producer.add_root(2).expect("add a late root");
    let both = producer.next_block().expect("tick 3");
    assert_eq!(both[(RAMP_FRAMES + 1) * 2], 1_000);
    assert_eq!(both[(RAMP_FRAMES + 1) * 2 + 1], -500);

    assert!(producer.remove_root(1));
    let only_late = producer.next_block().expect("tick 4");
    assert_eq!(only_late[(RAMP_FRAMES + 1) * 2], 0);
    assert_eq!(only_late[(RAMP_FRAMES + 1) * 2 + 1], 500);
    assert_eq!(producer.status(1).expect("root 1").state, RootState::Closed);
    wait_for_stop(&stop_rx, 1);

    assert!(producer.remove_root(2));
    wait_for_stop(&stop_rx, 2);
    assert_eq!(producer.roots().count(), 0);
    for _ in 0..3 {
        let silence = producer.next_block().expect("the producer stays alive");
        assert!(silence.iter().all(|sample| *sample == 0));
    }
    assert_eq!(producer.status(2).expect("root 2").state, RootState::Closed);
}

#[test]
fn removing_and_readding_a_root_keeps_stats_and_does_not_replay_old_blocks() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    let (stop_tx, stop_rx) = mpsc::channel();
    {
        let mut config = config.lock().expect("config");
        config.stop_events = Some(stop_tx);
        config
            .scripts
            .insert(1, constant_packets(0, 12, 1_000, 1_000));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");
    assert_eq!(producer.status(1).expect("root").opens, 1);
    assert!(producer.remove_root(1));
    wait_for_stop(&stop_rx, 1);
    let dropped_before = producer.status(1).expect("root").dropped;

    {
        let mut config = config.lock().expect("config");
        // The new source starts at the current tick, not at frame 0.
        config
            .scripts
            .insert(1, constant_packets(producer.position(), 12, -1_000, -1_000));
    }
    producer.add_root(1).expect("re-add");
    let block = producer.next_block().expect("tick 1");
    assert_eq!(
        block[(RAMP_FRAMES + 1) * 2],
        -1_000,
        "queued audio from the previous open must not replay"
    );
    let status = producer.status(1).expect("root");
    assert_eq!(status.opens, 2);
    assert_eq!(status.dropped, dropped_before);
}

#[test]
fn all_sources_gone_outputs_silence_and_keeps_the_producer_alive() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 2, 1_000, 1_000));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");
    assert!(producer.remove_root(1));

    for _ in 0..5 {
        let block = producer.next_block().expect("still alive");
        assert_eq!(block.len(), BLOCK_SAMPLES);
        assert!(block.iter().all(|sample| *sample == 0));
    }
    assert!(producer.failure().is_none());
}

#[test]
fn a_read_failure_before_the_first_block_is_reported_and_other_roots_continue() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, -1_000));
        config.scripts.insert(2, constant_packets(0, 6, 0, 500));
        config.read_failures.insert(
            2,
            ReadFailure {
                after_polls: 0,
                detail: "источник не стартовал".into(),
            },
        );
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let first = producer.next_block().expect("tick 0");
    assert_eq!(
        first[(RAMP_FRAMES + 1) * 2],
        1_000,
        "the healthy root still plays"
    );
    assert_eq!(
        first[(RAMP_FRAMES + 1) * 2 + 1],
        -1_000,
        "the failed root never contributed"
    );
    assert!(
        producer.failure().is_none(),
        "one failed root is not a terminal mixer failure"
    );
    let status = producer.status(2).expect("root 2");
    assert_eq!(status.state, RootState::Failed);
    assert_eq!(status.failure_kind, Some(MixErrorKind::SourceRead));
    assert_eq!(producer.take_error().map(|error| error.root), Some(2));
}

#[test]
fn removing_the_last_healthy_root_clears_terminal_state() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, -1_000));
        config.scripts.insert(2, constant_packets(0, 6, 0, 500));
        config.read_failures.insert(
            2,
            ReadFailure {
                after_polls: 0,
                detail: "источник закрыт".into(),
            },
        );
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");
    assert!(
        producer.failure().is_none(),
        "the healthy root keeps the mix alive"
    );
    assert!(producer.remove_root(1));
    assert!(
        producer.failure().is_none(),
        "an intentionally empty mix is not a terminal failure"
    );
    for _ in 0..3 {
        let block = producer.next_block().expect("still alive");
        assert!(block.iter().all(|sample| *sample == 0));
    }
}

#[test]
fn all_owned_roots_failing_is_a_terminal_failure() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 2, 1_000, 1_000));
        config.read_failures.insert(
            1,
            ReadFailure {
                after_polls: 0,
                detail: "захват закрыт".into(),
            },
        );
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    let block = producer.next_block().expect("still returns a block");
    assert!(block.iter().all(|sample| *sample == 0));
    let failure = producer
        .failure()
        .expect("the engine must see a terminal error");
    assert!(failure.contains("захват закрыт"), "{failure}");
    assert_eq!(producer.status(1).expect("root 1").state, RootState::Failed);
}

#[test]
fn a_failed_runtime_add_is_terminal_when_no_other_root_is_owned() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.failures.insert(2, "процесс недоступен".into());
    }
    let mut producer = start(&[], &config, &opened, &stopped).expect("empty plan starts");
    let error = producer.add_root(2).expect_err("the only root cannot open");
    assert_eq!(error.kind, MixErrorKind::SourceOpen(OpenFailure::Capture));
    assert!(
        producer.failure().is_some(),
        "a failed owned root with no healthy root must be terminal"
    );
    assert!(
        producer
            .next_block()
            .expect("still a block")
            .iter()
            .all(|s| *s == 0)
    );
    assert!(producer.remove_root(2) == false);
    assert!(
        producer.failure().is_none(),
        "removing the failed root intentionally clears the terminal state"
    );
}

#[test]
fn an_open_failure_fails_start_and_stops_already_opened_sources() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    let (stop_tx, stop_rx) = mpsc::channel();
    {
        let mut config = config.lock().expect("config");
        config.stop_events = Some(stop_tx);
        config
            .scripts
            .insert(1, constant_packets(0, 2, 1_000, 1_000));
        config.failures.insert(2, "процесс недоступен".into());
    }

    let error = match start(&[1, 2], &config, &opened, &stopped) {
        Ok(_) => panic!("start must fail when a planned root cannot open"),
        Err(error) => error,
    };
    assert_eq!(error.kind, MixErrorKind::SourceOpen(OpenFailure::Capture));
    assert_eq!(error.root, 2);
    assert!(error.detail.contains("недоступен"));
    assert!(error.to_string().contains("PID 2"));
    assert_eq!(*opened.lock().expect("open log"), vec![1, 2]);
    wait_for_stop(&stop_rx, 1);
}

#[test]
fn a_runtime_open_failure_is_reported_without_replacing_the_running_root() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, -1_000));
        config.failures.insert(2, "нет процесса".into());
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");

    let error = producer.add_root(2).expect_err("the late root must fail");
    assert_eq!(error.kind, MixErrorKind::SourceOpen(OpenFailure::Capture));
    assert_eq!(error.root, 2);
    assert_eq!(
        producer.take_error().as_ref().map(|error| error.root),
        Some(2)
    );
    assert_eq!(
        producer.status(2).expect("failed root").state,
        RootState::Failed
    );
    assert!(!producer.remove_root(2), "a failed root is not active");

    let still_running = producer.next_block().expect("tick 1");
    assert_eq!(
        still_running[(RAMP_FRAMES + 1) * 2],
        1_000,
        "the existing root keeps playing"
    );
    assert_eq!(*opened.lock().expect("open log"), vec![1, 2]);
}

#[test]
fn a_source_read_failure_drops_only_that_root_and_is_reported() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    let (stop_tx, stop_rx) = mpsc::channel();
    {
        let mut config = config.lock().expect("config");
        config.stop_events = Some(stop_tx);
        config
            .scripts
            .insert(1, constant_packets(0, 10, 1_000, -1_000));
        config.scripts.insert(2, constant_packets(0, 10, 0, 500));
        config.read_failures.insert(
            2,
            ReadFailure {
                after_polls: 1,
                detail: "поток закрыт".into(),
            },
        );
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let first = producer.next_block().expect("tick 0");
    assert_eq!(first[(RAMP_FRAMES + 1) * 2 + 1], -500);

    let second = producer.next_block().expect("tick 1");
    assert_eq!(
        second[(RAMP_FRAMES + 1) * 2],
        1_000,
        "the healthy root keeps playing"
    );
    assert_eq!(
        second[(RAMP_FRAMES + 1) * 2 + 1],
        -1_000,
        "the failed root is no longer mixed"
    );
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![1]);
    let status = producer.status(2).expect("root 2");
    assert_eq!(status.state, RootState::Failed);
    assert_eq!(status.failure.as_deref(), Some("поток закрыт"));
    assert_eq!(status.failure_kind, Some(MixErrorKind::SourceRead));
    assert!(
        producer.failure().is_none(),
        "one failed root must not stop a healthy mix"
    );
    let error = producer.take_error().expect("typed read error");
    assert_eq!(error.kind, MixErrorKind::SourceRead);
    assert_eq!(error.root, 2);
    wait_for_stop(&stop_rx, 2);
}

#[test]
fn removing_a_root_stops_the_source_off_the_audio_thread() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    let (stop_tx, stop_rx) = mpsc::channel();
    {
        let mut config = config.lock().expect("config");
        config.stop_events = Some(stop_tx);
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");
    let caller = thread::current().id();
    assert!(producer.remove_root(1));
    let stopped_on = wait_for_stop(&stop_rx, 1);
    assert_ne!(
        stopped_on, caller,
        "stop/join must run on the retire thread, not in the engine tick"
    );
    // The tick still has to be non-blocking after the source was retired.
    producer.next_block().expect("next tick");
}

mod factory;
mod markers;
