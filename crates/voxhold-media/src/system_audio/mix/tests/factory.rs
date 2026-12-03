//! Fail-closed identity tests for the production process-loopback factory.
//! They never open a real device: the first successful open uses a test opener,
//! and every rejection happens before the opener is called.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use super::*;
use crate::system_audio::{
    plan::{AudioSessionSnapshot, SessionRole, SessionState},
    process_tree::{ProcessNode, ProcessTree},
    timeline::BlockClock,
};

fn session(pid: u32, creation_time: u64) -> AudioSessionSnapshot {
    AudioSessionSnapshot {
        endpoint_id: "endpoint".into(),
        instance_id: 1,
        pid,
        creation_time: Some(creation_time),
        state: SessionState::Active,
        is_system_sounds: false,
        image_name: Some("game.exe".into()),
        role: SessionRole::Original,
    }
}

fn tree_with(pid: u32, creation_time: u64) -> ProcessTree {
    ProcessTree::new([ProcessNode {
        pid,
        parent: 0,
        image_name: Some("game.exe".into()),
        creation_time: Some(creation_time),
    }])
}

struct SilentSource;

impl CaptureSource for SilentSource {
    fn poll(&mut self, _now_frame: u64) -> Option<TimedBlock> {
        None
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn stop(&mut self) {}
}

#[test]
fn process_factory_rejects_a_reused_pid_before_opening_a_device() {
    let mut factory =
        ProcessLoopbackFactory::new().with_process_tree_provider(|| Ok(tree_with(7, 100)));
    factory.expect(session(7, 99));
    let error = match factory.open(7, BlockClock::new(0, 48_000), None) {
        Ok(_) => panic!("the factory must not open a reused PID"),
        Err(error) => error,
    };
    assert_eq!(error.kind, OpenFailure::IdentityChanged);
    assert!(error.detail.contains("сменился"));
}

#[test]
fn process_factory_fails_closed_without_an_expected_identity() {
    let mut factory =
        ProcessLoopbackFactory::new().with_process_tree_provider(|| Ok(tree_with(7, 100)));
    let error = match factory.open(7, BlockClock::new(0, 48_000), None) {
        Ok(_) => panic!("a bare PID must never open a capture"),
        Err(error) => error,
    };
    assert_eq!(error.kind, OpenFailure::IdentityChanged);
}

#[test]
fn process_factory_fails_closed_without_a_fresh_snapshot_provider() {
    let mut factory = ProcessLoopbackFactory::new();
    factory.expect(session(7, 100));
    let error = match factory.open(7, BlockClock::new(0, 48_000), None) {
        Ok(_) => panic!("an unverified identity must never open a capture"),
        Err(error) => error,
    };
    assert_eq!(error.kind, OpenFailure::SnapshotUnavailable);
}

fn producer_with_two_snapshots(second: ProcessTree) -> (MultiSourceProducer, Arc<Mutex<usize>>) {
    let trees = Arc::new(Mutex::new(VecDeque::from([
        tree_with(7, 100),
        tree_with(7, 100),
        second,
    ])));
    let provider_trees = trees.clone();
    let opens = Arc::new(Mutex::new(0_usize));
    let opener_opens = opens.clone();
    let mut factory = ProcessLoopbackFactory::new()
        .with_process_tree_provider(move || {
            provider_trees
                .lock()
                .expect("trees")
                .pop_front()
                .ok_or_else(|| "no fresh tree".to_owned())
        })
        .with_test_opener(move |_root| {
            *opener_opens.lock().expect("opens") += 1;
            Ok(Box::new(SilentSource))
        });
    factory.expect(session(7, 100));
    let producer = MultiSourceProducer::start_with(
        &plan(&[7]),
        Box::new(factory),
        BlockClock::new(0, 48_000),
        0,
    )
    .expect("start with the first snapshot");
    (producer, opens)
}

#[test]
fn process_factory_rechecks_a_changed_tree_before_add_root() {
    let (mut producer, opens) = producer_with_two_snapshots(tree_with(7, 200));
    assert!(producer.remove_root(7));

    let error = producer
        .add_root(7)
        .expect_err("the second snapshot has a different creation time");
    assert_eq!(
        error.kind,
        MixErrorKind::SourceOpen(OpenFailure::IdentityChanged)
    );
    assert_eq!(
        *opens.lock().expect("opens"),
        1,
        "the rejected PID must not reach the capture opener"
    );
}

#[test]
fn process_factory_rechecks_a_removed_tree_before_add_root() {
    // The process exited between `start` and `add_root`: the fresh snapshot no
    // longer contains PID 7, so the stale expected identity must not open a
    // bare PID (which Windows may already have handed to another process).
    let (mut producer, opens) = producer_with_two_snapshots(ProcessTree::default());
    assert!(producer.remove_root(7));

    let error = producer
        .add_root(7)
        .expect_err("a PID absent from the fresh tree must not open");
    assert_eq!(
        error.kind,
        MixErrorKind::SourceOpen(OpenFailure::IdentityChanged)
    );
    assert_eq!(
        *opens.lock().expect("opens"),
        1,
        "the missing PID must not reach the capture opener"
    );
}

#[test]
fn process_factory_stops_the_capture_when_post_open_identity_changes() {
    let trees = Arc::new(Mutex::new(VecDeque::from([
        tree_with(7, 100),
        tree_with(7, 200),
    ])));
    let provider_trees = trees.clone();
    let stopped = Arc::new(Mutex::new(false));
    let opener_stopped = stopped.clone();
    let mut factory = ProcessLoopbackFactory::new()
        .with_process_tree_provider(move || {
            provider_trees
                .lock()
                .expect("trees")
                .pop_front()
                .ok_or_else(|| "no fresh tree".to_owned())
        })
        .with_test_opener(move |_root| {
            Ok(Box::new(StopProbeSource {
                stopped: opener_stopped.clone(),
            }))
        });
    factory.expect(session(7, 100));

    let error = match factory.open(7, BlockClock::new(0, 48_000), None) {
        Ok(_) => panic!("the post-open snapshot must reject PID reuse"),
        Err(error) => error,
    };
    assert_eq!(error.kind, OpenFailure::IdentityChanged);
    assert!(
        *stopped.lock().expect("stopped"),
        "the already opened capture must be stopped"
    );
}

#[test]
fn process_factory_adds_a_new_session_outside_the_initial_plan() {
    let trees = Arc::new(Mutex::new(VecDeque::from([
        tree_with(1, 100),
        tree_with(1, 100),
        tree_with(2, 200),
        tree_with(2, 200),
        tree_with(2, 200),
        tree_with(2, 200),
    ])));
    let provider_trees = trees.clone();
    let mut factory = ProcessLoopbackFactory::new()
        .with_process_tree_provider(move || {
            provider_trees
                .lock()
                .expect("trees")
                .pop_front()
                .ok_or_else(|| "no fresh tree".to_owned())
        })
        .with_test_opener(|_root| Ok(Box::new(SilentSource)));
    factory.expect(session(1, 100));
    let mut producer = MultiSourceProducer::start_with(
        &plan(&[1]),
        Box::new(factory),
        BlockClock::new(0, 48_000),
        0,
    )
    .expect("start");

    producer
        .add_root_with_session(2, session(2, 200))
        .expect("a new identity-aware root opens and inserts");
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(producer.status(2).expect("root 2").state, RootState::Ready);

    assert!(producer.remove_root(2));
    producer
        .add_root(2)
        .expect("the proven identity is reused for a bare re-add");
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![1, 2]);
}

#[test]
fn a_worker_can_open_a_root_and_the_owner_inserts_it() {
    let trees = Arc::new(Mutex::new(VecDeque::from([
        tree_with(1, 100),
        tree_with(1, 100),
        tree_with(2, 200),
        tree_with(2, 200),
    ])));
    let provider_trees = trees.clone();
    let mut factory = ProcessLoopbackFactory::new()
        .with_process_tree_provider(move || {
            provider_trees
                .lock()
                .expect("trees")
                .pop_front()
                .ok_or_else(|| "no fresh tree".to_owned())
        })
        .with_test_opener(|_root| Ok(Box::new(SilentSource)));
    factory.expect(session(1, 100));
    let mut producer = MultiSourceProducer::start_with(
        &plan(&[1]),
        Box::new(factory),
        BlockClock::new(0, 48_000),
        0,
    )
    .expect("start");

    let opener = producer.opener();
    let session = session(2, 200);
    let prepared = std::thread::spawn(move || opener.open(2, Some(&session)))
        .join()
        .expect("worker")
        .expect("open");
    producer.insert_root(prepared).expect("insert");
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![1, 2]);
}

struct StopProbeSource {
    stopped: Arc<Mutex<bool>>,
}

impl CaptureSource for StopProbeSource {
    fn poll(&mut self, _now_frame: u64) -> Option<TimedBlock> {
        None
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn stop(&mut self) {
        *self.stopped.lock().expect("stopped") = true;
    }
}

#[test]
fn process_factory_fails_closed_when_the_fresh_snapshot_is_unavailable() {
    let trees = Arc::new(Mutex::new(VecDeque::from([
        tree_with(7, 100),
        tree_with(7, 100),
    ])));
    let provider_trees = trees.clone();
    let opens = Arc::new(Mutex::new(0_usize));
    let opener_opens = opens.clone();
    let mut factory = ProcessLoopbackFactory::new()
        .with_process_tree_provider(move || {
            provider_trees
                .lock()
                .expect("trees")
                .pop_front()
                .ok_or_else(|| "snapshot failed".to_owned())
        })
        .with_test_opener(move |_root| {
            *opener_opens.lock().expect("opens") += 1;
            Ok(Box::new(SilentSource))
        });
    factory.expect(session(7, 100));

    let mut producer = MultiSourceProducer::start_with(
        &plan(&[7]),
        Box::new(factory),
        BlockClock::new(0, 48_000),
        0,
    )
    .expect("start with the first snapshot");
    assert!(producer.remove_root(7));

    let error = producer
        .add_root(7)
        .expect_err("without a fresh snapshot the open must fail closed");
    assert_eq!(
        error.kind,
        MixErrorKind::SourceOpen(OpenFailure::SnapshotUnavailable)
    );
    assert_eq!(
        *opens.lock().expect("opens"),
        1,
        "an unavailable snapshot must not reach the capture opener"
    );
}
