//! Deterministic tests of the live monitor refresh.
//!
//! The worker runs for real, but its timer is a long interval and the test
//! wakes it explicitly; every completion is observed through a channel. No test
//! sleeps and no device or COM is opened.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver},
    },
    time::Duration,
};

use super::*;
use crate::system_audio::{
    BLOCK_FRAMES, BLOCK_SAMPLES,
    enumerator::{RawSession, RoleMap, snapshot as attach_snapshot},
    mix::{CaptureSource, CaptureSourceFactory, MultiSourceProducer, SourceOpenError},
    plan::{AudioSessionSnapshot, CapturePlan, SessionState},
    process_tree::{ProcessNode, ProcessTree},
    timeline::{BlockClock, TimedBlock},
};

const LOCAL_PID: u32 = 999;
const LOCAL_IMAGE: &str = "voxhold-native-rust.exe";
/// Long enough that only an explicit test tick wakes the worker. This keeps the
/// tests independent of wall-clock time.
const TEST_INTERVAL: Duration = Duration::from_secs(3_600);

type Log = Arc<Mutex<Vec<u32>>>;

fn node(pid: u32, image: Option<&str>, creation_time: u64) -> ProcessNode {
    ProcessNode {
        pid,
        parent: 0,
        image_name: image.map(str::to_owned),
        creation_time: Some(creation_time),
    }
}

fn snapshot_of(procs: &[(u32, Option<&str>, u64)]) -> CaptureSnapshot {
    let mut nodes = vec![node(LOCAL_PID, Some(LOCAL_IMAGE), 1)];
    for (pid, image, creation_time) in procs {
        nodes.push(node(*pid, *image, *creation_time));
    }
    let tree = ProcessTree::new(nodes);
    let raws: Vec<RawSession> = procs
        .iter()
        .enumerate()
        .map(|(index, (pid, image, _))| RawSession {
            endpoint_id: "endpoint".into(),
            instance_id: index as u64 + 1,
            pid: *pid,
            state: SessionState::Active,
            is_system_sounds: false,
            image_name: image.map(|name| format!("C:\\Apps\\{name}")),
        })
        .collect();
    let roles = RoleMap::from_raw_sessions(&raws, &tree);
    let sessions = raws
        .iter()
        .map(|raw| attach_snapshot(raw, &tree, &roles))
        .collect();
    CaptureSnapshot { tree, sessions }
}

fn game() -> (u32, Option<&'static str>, u64) {
    (100, Some("game.exe"), 100)
}

fn music() -> (u32, Option<&'static str>, u64) {
    (200, Some("music.exe"), 200)
}

fn fxsound() -> (u32, Option<&'static str>, u64) {
    (300, Some("fxsound.exe"), 300)
}

struct FakeSnapshots {
    queue: Mutex<VecDeque<CaptureSnapshot>>,
}

impl FakeSnapshots {
    fn new(queue: Vec<CaptureSnapshot>) -> Self {
        Self {
            queue: Mutex::new(queue.into()),
        }
    }
}

impl RefreshSnapshot for FakeSnapshots {
    fn snapshot(&self) -> Result<CaptureSnapshot, String> {
        self.queue
            .lock()
            .expect("snapshot queue")
            .pop_front()
            .ok_or_else(|| "no more snapshots".to_owned())
    }
}

struct ToneSource {
    root: u32,
    stopped: Log,
    stop_events: Option<mpsc::Sender<u32>>,
    last: Option<u64>,
    done: bool,
}

impl CaptureSource for ToneSource {
    fn poll(&mut self, now_frame: u64) -> Option<TimedBlock> {
        if self.done || self.last == Some(now_frame) {
            return None;
        }
        self.last = Some(now_frame);
        let value = (self.root % 1_000) as i16;
        let mut samples = vec![0_i16; BLOCK_SAMPLES];
        for frame in 0..BLOCK_FRAMES as usize {
            samples[frame * 2] = value;
            samples[frame * 2 + 1] = -value;
        }
        Some(TimedBlock {
            start_frame: now_frame,
            samples,
        })
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn stop(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        self.stopped.lock().expect("stop log").push(self.root);
        if let Some(events) = &self.stop_events {
            let _ = events.send(self.root);
        }
    }
}

struct TestFactory {
    opened: Log,
    stopped: Log,
    stop_events: Option<mpsc::Sender<u32>>,
}

impl CaptureSourceFactory for TestFactory {
    fn open(
        &mut self,
        root: u32,
        _clock: BlockClock,
        _session: Option<&AudioSessionSnapshot>,
    ) -> Result<Box<dyn CaptureSource>, SourceOpenError> {
        self.opened.lock().expect("open log").push(root);
        Ok(Box::new(ToneSource {
            root,
            stopped: self.stopped.clone(),
            stop_events: self.stop_events.clone(),
            last: None,
            done: false,
        }))
    }
}

struct Harness {
    producer: RefreshProducer,
    done: Receiver<()>,
    exited: Receiver<()>,
    opened: Log,
    stop_events: Receiver<u32>,
}

impl Harness {
    fn new(initial: &[u32], snapshots: Vec<CaptureSnapshot>) -> Self {
        let opened = Log::default();
        let stopped = Log::default();
        let (stop_tx, stop_events) = mpsc::channel();
        let factory = TestFactory {
            opened: opened.clone(),
            stopped,
            stop_events: Some(stop_tx),
        };
        let plan = CapturePlan {
            roots: initial.to_vec(),
            ..CapturePlan::default()
        };
        let producer = MultiSourceProducer::start_with(
            &plan,
            Box::new(factory),
            BlockClock::new(0, 48_000),
            0,
        )
        .expect("the initial plan opens");
        let active: BTreeMap<u32, Option<u64>> = producer
            .roots()
            .map(|pid| (pid, Some(u64::from(pid))))
            .collect();
        let (done_tx, done) = mpsc::channel();
        let (exited_tx, exited) = mpsc::channel();
        let (refresh, commands) = MonitorRefresh::spawn_probed(
            Box::new(FakeSnapshots::new(snapshots)),
            LOCAL_PID,
            Some(LOCAL_IMAGE.into()),
            producer.opener(),
            active,
            TEST_INTERVAL,
            done_tx,
            exited_tx,
        );
        Self {
            producer: RefreshProducer::new(producer, refresh, commands),
            done,
            exited,
            opened,
            stop_events,
        }
    }

    /// Run exactly one worker enumeration and wait for the commands it queued.
    fn refresh(&self) {
        self.producer.tick();
        self.done
            .recv_timeout(Duration::from_secs(2))
            .expect("the refresh worker completes one pass");
    }

    fn block(&mut self) -> Vec<i16> {
        self.producer.next_block().expect("the track stays alive")
    }

    fn roots(&self) -> Vec<u32> {
        self.producer.producer.roots().collect()
    }

    fn opened(&self) -> Vec<u32> {
        self.opened.lock().expect("open log").clone()
    }

    fn take_notice(&mut self) -> Option<String> {
        self.producer.take_notice()
    }
}

fn left_at(block: &[i16], frame: usize) -> i16 {
    block[frame * 2]
}

#[test]
fn a_late_music_start_is_opened_once_and_added() {
    let both = snapshot_of(&[game(), music()]);
    let mut harness = Harness::new(&[100], vec![both.clone(), both]);

    harness.refresh();
    let block = harness.block();
    assert_eq!(harness.roots(), vec![100, 200]);
    assert_eq!(
        harness.opened(),
        vec![100, 200],
        "the late root opens exactly once"
    );
    assert_eq!(
        left_at(&block, BLOCK_FRAMES as usize - 1),
        300,
        "the late music is mixed with the game"
    );
    assert_eq!(block[(BLOCK_FRAMES as usize - 1) * 2 + 1], -300);

    // A second identical snapshot must not open the active root again.
    harness.refresh();
    harness.block();
    assert_eq!(harness.roots(), vec![100, 200]);
    assert_eq!(
        harness.opened(),
        vec![100, 200],
        "a duplicate refresh never reopens a root"
    );
}

#[test]
fn a_duplicate_refresh_of_an_active_root_opens_nothing() {
    let only_game = snapshot_of(&[game()]);
    let mut harness = Harness::new(&[100], vec![only_game.clone(), only_game]);

    harness.refresh();
    harness.block();
    harness.refresh();
    harness.block();

    assert_eq!(harness.roots(), vec![100]);
    assert_eq!(harness.opened(), vec![100], "the active root never reopens");
}

#[test]
fn a_closed_root_is_removed_while_the_other_root_keeps_playing() {
    let only_game = snapshot_of(&[game()]);
    let mut harness = Harness::new(&[100, 200], vec![only_game]);

    // Let both sources play once so the removal has a real last level to fade.
    harness.block();
    harness.refresh();
    harness.block();

    assert_eq!(harness.roots(), vec![100], "the closed root is gone");
    let status = harness
        .producer
        .producer
        .status(200)
        .expect("the removed root keeps a status");
    assert_eq!(status.state, crate::system_audio::mix::RootState::Closed);
    assert_eq!(
        harness
            .stop_events
            .recv_timeout(Duration::from_secs(2))
            .expect("the removed capture is stopped off the tick"),
        200
    );

    let block = harness.block();
    assert_eq!(
        left_at(&block, BLOCK_FRAMES as usize - 1),
        100,
        "the other root keeps playing"
    );
}

#[test]
fn a_known_mixer_start_and_stop_is_never_captured() {
    let game_and_mixer = snapshot_of(&[game(), fxsound()]);
    let mixer_only = snapshot_of(&[fxsound()]);
    let mut harness = Harness::new(&[100], vec![game_and_mixer, mixer_only]);

    harness.block();
    harness.refresh();
    harness.block();
    assert_eq!(harness.roots(), vec![100], "the game stays the only root");
    assert_eq!(
        harness.opened(),
        vec![100],
        "the known re-output must never be opened"
    );

    // The game closes; the mixer session remains. Its re-output stays excluded,
    // the game root is removed and nothing replaces it.
    harness.refresh();
    harness.block();
    assert!(harness.roots().is_empty());
    assert!(!harness.opened().contains(&300));
    assert!(harness.producer.failure().is_none());
}

#[test]
fn an_unconfirmed_plan_adds_no_root_and_shows_one_notice() {
    let risky = snapshot_of(&[game(), (400, None, 400)]);
    let mut harness = Harness::new(&[100], vec![risky.clone(), risky]);

    harness.block();
    harness.refresh();
    harness.block();

    assert_eq!(harness.roots(), vec![100], "no guessed root is added");
    assert_eq!(harness.opened(), vec![100], "PID 400 is never opened");
    let notice = harness.take_notice().expect("one user-visible notice");
    assert!(
        notice.contains("не подтверждены"),
        "the notice names the boundary: {notice}"
    );
    assert!(
        !notice.contains("устройство") && !notice.contains("Всё"),
        "the notice must not describe a device fallback: {notice}"
    );

    // The same boundary is not repeated on every refresh.
    harness.refresh();
    harness.block();
    assert!(harness.take_notice().is_none());
    assert_eq!(harness.roots(), vec![100]);
    assert!(
        harness.producer.failure().is_none(),
        "the confirmed root keeps the track alive"
    );
}

#[test]
fn all_roots_closed_is_silence_and_a_later_root_resumes() {
    let empty = snapshot_of(&[]);
    let late_music = snapshot_of(&[music()]);
    let mut harness = Harness::new(&[100], vec![empty, late_music]);

    harness.block();
    harness.refresh();
    let fade = harness.block();
    assert!(fade.iter().any(|sample| *sample != 0), "removal fades out");

    for _ in 0..3 {
        let silence = harness.block();
        assert!(
            silence.iter().all(|sample| *sample == 0),
            "no root means exact silence"
        );
    }
    assert!(harness.roots().is_empty());
    assert!(
        harness.producer.failure().is_none(),
        "an intentionally empty monitor track stays alive"
    );

    harness.refresh();
    let resumed = harness.block();
    assert_eq!(harness.roots(), vec![200]);
    assert_eq!(
        left_at(&resumed, BLOCK_FRAMES as usize - 1),
        200,
        "the later root resumes the same track"
    );
}

#[test]
fn shutdown_joins_the_worker_and_retires_active_and_queued_sources() {
    let both = snapshot_of(&[game(), music()]);
    let harness = Harness::new(&[100], vec![both]);

    // The worker opens the late root and queues its prepared capture, but the
    // owner tick never applies it.
    harness.refresh();

    let Harness {
        producer,
        exited,
        stop_events,
        ..
    } = harness;
    drop(producer);
    exited
        .recv_timeout(Duration::from_secs(2))
        .expect("the refresh worker thread exits with the publication");

    let mut stopped = vec![
        stop_events
            .recv_timeout(Duration::from_secs(2))
            .expect("the active source is retired"),
        stop_events
            .recv_timeout(Duration::from_secs(2))
            .expect("the queued prepared source is discarded"),
    ];
    stopped.sort_unstable();
    assert_eq!(
        stopped,
        vec![100, 200],
        "no active or prepared capture leaks past shutdown"
    );
}

// A window share resolves to one process-tree INCLUDE and never constructs the
// monitor refresh. The route contract lives in `wire`; this assertion keeps the
// boundary visible next to the refresh tests.
#[test]
fn the_refresh_is_monitor_only() {
    let window = crate::system_audio::wire::route_for_with(
        crate::system_audio::AudioScope::WindowApplication,
        &crate::screen_capture::ScreenSource {
            id: 0x1234,
            kind: crate::screen_capture::SourceKind::Window,
            title: "Демонстрация".into(),
            display_id: -1,
            width: 1280,
            height: 720,
            monitor: None,
        },
        |_| Ok(4_242),
    )
    .expect("a window resolves to one process");
    assert_eq!(
        window,
        crate::system_audio::wire::AudioRoute::Scope(crate::system_audio::CaptureScope::Process {
            pid: 4_242
        }),
        "a window keeps its single scope, not the monitor refresh"
    );
}

#[test]
fn swapping_the_last_root_for_a_new_one_in_one_tick_never_drops_the_new_root() {
    let only_music = snapshot_of(&[music()]);
    let mut harness = Harness::new(&[100], vec![only_music]);

    harness.block();
    harness.refresh();
    let block = harness.block();

    assert_eq!(harness.roots(), vec![200]);
    assert_eq!(harness.opened(), vec![100, 200]);
    assert_eq!(left_at(&block, BLOCK_FRAMES as usize - 1), 200);
}

#[test]
fn pid_reuse_with_a_new_creation_time_replaces_the_capture() {
    let reused = snapshot_of(&[(100, Some("newgame.exe"), 9_999)]);
    let mut harness = Harness::new(&[100], vec![reused]);

    harness.block();
    harness.refresh();
    harness.block();

    assert_eq!(harness.roots(), vec![100]);
    assert_eq!(harness.opened(), vec![100, 100]);
}

#[test]
fn dropping_a_refresh_producer_with_a_full_command_channel_never_deadlocks() {
    let many: Vec<(u32, Option<&'static str>, u64)> = (1_000..1_030)
        .map(|pid| (pid, Some("app.exe"), u64::from(pid)))
        .collect();
    let full = snapshot_of(&many);
    let harness = Harness::new(&[], vec![full]);

    harness.producer.tick();
    let exited = harness.exited;
    drop(harness.producer);
    exited
        .recv_timeout(Duration::from_secs(2))
        .expect("worker must exit even if bounded commands channel was full");
}

#[test]
fn an_unconfirmed_notice_clears_when_the_next_refresh_confirms() {
    let risky = snapshot_of(&[game(), (400, None, 400)]);
    let clean = snapshot_of(&[game()]);
    let mut harness = Harness::new(&[100], vec![risky, clean]);

    harness.refresh();
    harness.block();
    assert!(harness.take_notice().is_some_and(|text| !text.is_empty()));

    harness.refresh();
    harness.block();
    assert_eq!(
        harness.take_notice().as_deref(),
        Some(""),
        "a confirmed snapshot emits ClearNotice"
    );
}
