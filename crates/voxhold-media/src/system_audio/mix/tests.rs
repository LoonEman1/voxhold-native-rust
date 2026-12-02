//! Fakes for the multi-process mixer core. No WASAPI, COM or device is used;
//! the test clock is the explicit `Timeline` driven by `next_block`.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};

use super::*;
use crate::{
    publisher::engine::audio_tests::audio_marker::{Burst, MarkerProducer, count_bursts},
    system_audio::{
        BLOCK_FRAMES, BLOCK_SAMPLES, SAMPLE_RATE,
        process_tree::{ProcessIdentity, ProcessNode, ProcessTree},
        timeline::{BlockClock, TimedBlock},
    },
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

#[derive(Default)]
struct FakeConfig {
    scripts: BTreeMap<u32, Vec<Packet>>,
    failures: BTreeMap<u32, String>,
    read_failures: BTreeMap<u32, ReadFailure>,
}

struct FakeSource {
    packets: VecDeque<Packet>,
    polls: usize,
    read_failure: Option<ReadFailure>,
    stopped: bool,
    root: u32,
    stop_log: Log,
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
        Ok(Box::new(FakeSource {
            packets: packets.into(),
            polls: 0,
            read_failure,
            stopped: false,
            root,
            stop_log: self.stopped.clone(),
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

fn marker_packets(bursts: Vec<Burst>, max_ms: u32, start_frame: u64) -> Vec<Packet> {
    let mut source = MarkerProducer::new(bursts, max_ms);
    let blocks = (max_ms / 10) as u64;
    (0..blocks)
        .map(|index| {
            let start = start_frame + index * BLOCK_FRAMES as u64;
            Packet {
                available_at: start,
                start_frame: start,
                samples: source.next_block().expect("marker block"),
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
    assert_eq!(producer.dropped(), status.dropped);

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
    assert_eq!(producer.dropped(), 3);
}

#[test]
fn roots_can_be_added_and_removed_during_playback() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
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
    assert!(stopped.lock().expect("stop log").contains(&1));

    assert!(producer.remove_root(2));
    assert_eq!(producer.roots().count(), 0);
    for _ in 0..3 {
        let silence = producer.next_block().expect("the producer stays alive");
        assert!(silence.iter().all(|sample| *sample == 0));
    }
    assert_eq!(producer.status(2).expect("root 2").state, RootState::Closed);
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
fn an_open_failure_fails_start_and_stops_already_opened_sources() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 2, 1_000, 1_000));
        config.failures.insert(2, "процесс недоступен".into());
    }

    let error = match start(&[1, 2], &config, &opened, &stopped) {
        Ok(_) => panic!("start must fail when a planned root cannot open"),
        Err(error) => error,
    };
    assert_eq!(error.kind, MixErrorKind::SourceOpen);
    assert_eq!(error.root, 2);
    assert!(error.detail.contains("недоступен"));
    assert!(error.to_string().contains("PID 2"));
    assert_eq!(*opened.lock().expect("open log"), vec![1, 2]);
    assert_eq!(
        *stopped.lock().expect("stop log"),
        vec![1],
        "the already opened source is stopped, not reused"
    );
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
    assert_eq!(error.kind, MixErrorKind::SourceOpen);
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
fn independent_sources_each_keep_one_marker_copy() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.scripts.insert(
            1,
            marker_packets(vec![Burst::new(100, 40, 400.0, 0.08)], 1_000, 0),
        );
        config.scripts.insert(
            2,
            marker_packets(vec![Burst::new(600, 40, 400.0, 0.08)], 1_000, 0),
        );
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let mono = render_left(&mut producer, 100);
    let counted = count_bursts(&mono, 400.0);
    assert_eq!(
        counted.count, 2,
        "one copy per source, not two: {counted:?}"
    );
    assert!(
        counted.starts_ms[0].abs_diff(120) <= 25 && counted.starts_ms[1].abs_diff(620) <= 25,
        "{counted:?}"
    );
}

#[test]
fn a_duplicated_source_at_another_time_is_two_copies() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.scripts.insert(
            1,
            marker_packets(vec![Burst::new(100, 40, 400.0, 0.08)], 1_000, 0),
        );
        // The same marker arrives again through a second root 500 ms later.
        config.scripts.insert(
            2,
            marker_packets(vec![Burst::new(100, 40, 400.0, 0.08)], 1_000, 24_000),
        );
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let mono = render_left(&mut producer, 120);
    let counted = count_bursts(&mono, 400.0);
    assert_eq!(
        counted.count, 2,
        "the duplicate is not collapsed: {counted:?}"
    );
    assert!(
        counted.starts_ms[0].abs_diff(120) <= 25 && counted.starts_ms[1].abs_diff(620) <= 25,
        "{counted:?}"
    );
}

#[test]
fn process_factory_rejects_a_reused_pid_before_opening_a_device() {
    let tree = ProcessTree::new([ProcessNode {
        pid: 7,
        parent: 0,
        image_name: Some("game.exe".into()),
        creation_time: Some(100),
    }]);
    let mut factory = ProcessLoopbackFactory::new().with_process_tree(tree);
    factory.expect(ProcessIdentity {
        pid: 7,
        creation_time: Some(99),
    });
    let error = match factory.open(7, BlockClock::new(0, 48_000)) {
        Ok(_) => panic!("the factory must not open a reused PID"),
        Err(error) => error,
    };
    assert_eq!(error.kind, OpenFailure::IdentityChanged);
    assert!(error.detail.contains("сменился"));
}

#[test]
fn a_source_read_failure_drops_only_that_root_and_is_reported() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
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
    let error = producer.take_error().expect("typed read error");
    assert_eq!(error.kind, MixErrorKind::SourceRead);
    assert_eq!(error.root, 2);
    assert!(stopped.lock().expect("stop log").contains(&2));
}
