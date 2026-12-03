//! Runtime add/removal contracts: request epochs, stale prepared audits, and
//! non-blocking discard.

use std::{
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use super::*;

#[test]
fn add_root_does_not_open_a_second_capture_for_an_active_root() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    assert_eq!(*opened.lock().expect("open log"), vec![1]);

    producer.add_root(1).expect("already active is a no-op");
    assert_eq!(
        *opened.lock().expect("open log"),
        vec![1],
        "an active root must not trigger another capture open"
    );
}

#[test]
fn a_stale_prepared_root_is_ignored_after_the_mix_becomes_empty() {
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
        config.scripts.insert(2, constant_packets(0, 6, 0, 500));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    let opener = producer.opener();
    let prepared = opener.open(2, None).expect("worker opens root 2");

    assert!(producer.remove_root(1));
    producer
        .insert_root(prepared)
        .expect("stale insert is ignored");
    assert_eq!(producer.roots().count(), 0);
    assert!(producer.status(2).is_none());
    wait_for_stop(&stop_rx, 2);
}

#[test]
fn a_late_open_error_does_not_rearm_terminal_after_the_mix_is_empty() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
        config.failures.insert(3, "поздний отказ".into());
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    let failure = producer
        .opener()
        .open(3, None)
        .expect_err("the configured open fails");
    assert!(producer.remove_root(1));
    assert!(producer.failure().is_none());
    producer.record_open_error(failure);
    assert!(
        producer.failure().is_none(),
        "a late error for a removed root must not re-arm terminal failure"
    );
    assert!(producer.status(3).is_none());
    assert!(producer.take_error().is_none());
}

#[test]
fn removing_a_failed_root_without_a_track_closes_its_status() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.failures.insert(2, "процесс недоступен".into());
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.add_root(2).expect_err("root 2 cannot open");
    assert_eq!(producer.status(2).expect("root 2").state, RootState::Failed);

    assert!(!producer.remove_root(2), "a failed root has no track");
    let status = producer.status(2).expect("the closed status is kept");
    assert_eq!(status.state, RootState::Closed);
    assert!(status.failure.is_none(), "the dismissed failure is cleared");
    assert!(status.failure_kind.is_none());
    assert!(producer.failure().is_none(), "root 1 is still healthy");
}

#[test]
fn record_open_error_marks_a_fresh_failure_once() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
        config.failures.insert(3, "свежий отказ".into());
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    let failure = producer
        .opener()
        .open(3, None)
        .expect_err("the configured open fails");
    producer.record_open_error(failure);
    let status = producer.status(3).expect("root 3 status");
    assert_eq!(status.state, RootState::Failed);
    assert_eq!(
        status.failure_kind,
        Some(MixErrorKind::SourceOpen(OpenFailure::Capture))
    );
    assert_eq!(status.opens, 0, "a failed open is not an inserted capture");
    assert_eq!(producer.take_error().map(|error| error.root), Some(3));
    assert!(producer.failure().is_none(), "root 1 is still healthy");
}

#[test]
fn a_read_failure_after_audio_fades_from_the_first_frame() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 4, 1_000, -1_000));
        config.read_failures.insert(
            1,
            ReadFailure {
                after_polls: 1,
                detail: "обрыв после первого блока".into(),
            },
        );
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");
    let fade = producer.next_block().expect("fade after the read failure");
    assert!(
        fade[0] > 0,
        "the fade starts on the first frame instead of clicking"
    );
    assert_eq!(fade[RAMP_FRAMES * 2], 0);
    assert!(producer.failure().is_some());
}

#[test]
fn clear_all_invalidates_a_per_root_epoch_above_global() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
        config.scripts.insert(2, constant_packets(0, 6, 0, 500));
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    assert!(producer.remove_root(1));
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
    }
    let prepared = producer.opener().open(1, None).expect("open root 1");

    assert!(producer.remove_root(2));
    producer
        .insert_root(prepared)
        .expect("stale insert is ignored");
    assert_eq!(producer.roots().count(), 0);
    assert!(producer.failure().is_none());
}

#[test]
fn clear_all_invalidates_a_late_per_root_error_above_global() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
        config.scripts.insert(2, constant_packets(0, 6, 0, 500));
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    assert!(producer.remove_root(1));
    {
        let mut config = config.lock().expect("config");
        config.failures.insert(1, "поздний отказ".into());
    }
    let failure = producer
        .opener()
        .open(1, None)
        .expect_err("configured root 1 open fails");

    assert!(producer.remove_root(2));
    producer.record_open_error(failure);
    assert!(producer.failure().is_none());
    assert!(
        producer.status(1).is_some(),
        "the removal status is preserved"
    );
    assert!(producer.take_error().is_none());
}

#[test]
fn removing_root_1_while_root_2_plays_ignores_a_stale_prepared_root_1() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
        config.scripts.insert(2, constant_packets(0, 6, 0, 500));
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
    }
    let prepared = producer
        .opener()
        .open(1, None)
        .expect("open duplicate root 1");
    assert!(producer.remove_root(1));
    producer
        .insert_root(prepared)
        .expect("stale insert is ignored");

    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![2]);
    let block = producer.next_block().expect("root 2 still plays");
    assert_eq!(block[(RAMP_FRAMES + 1) * 2], 0);
    assert_eq!(block[(RAMP_FRAMES + 1) * 2 + 1], 500);
}

#[test]
fn inserting_two_prepared_copies_of_one_root_keeps_one_track() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    let (stop_tx, stop_rx) = mpsc::channel();
    {
        let mut config = config.lock().expect("config");
        config.stop_events = Some(stop_tx);
    }
    let mut producer = start(&[], &config, &opened, &stopped).expect("empty start");
    let opener = producer.opener();
    let first = opener.open(1, None).expect("first open");
    let second = opener.open(1, None).expect("second open");
    producer.insert_root(first).expect("insert first");
    producer.insert_root(second).expect("second is ignored");
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![1]);
    assert_eq!(producer.status(1).expect("root 1").opens, 1);
    wait_for_stop(&stop_rx, 1);
}

#[test]
fn record_open_error_for_an_active_root_is_ignored() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    {
        let mut config = config.lock().expect("config");
        config.failures.insert(1, "дубль".into());
    }
    let failure = producer
        .opener()
        .open(1, None)
        .expect_err("duplicate open fails");
    producer.record_open_error(failure);
    assert!(producer.failure().is_none());
    assert!(producer.take_error().is_none());
    assert_eq!(producer.status(1).expect("root 1").state, RootState::Ready);
}

#[test]
fn a_read_failure_invalidates_an_in_flight_prepared_root() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.read_failures.insert(
            1,
            ReadFailure {
                after_polls: 0,
                detail: "сбой после открытия".into(),
            },
        );
    }
    let mut producer = start(&[], &config, &opened, &stopped).expect("empty start");
    let opener = producer.opener();
    let first = opener.open(1, None).expect("first prepared root");
    let second = opener.open(1, None).expect("second prepared root");
    producer.insert_root(first).expect("insert first");
    producer.next_block().expect("detect read failure");
    assert!(producer.failure().is_some());
    assert_eq!(producer.roots().count(), 0);

    producer
        .insert_root(second)
        .expect("prepared root from before the failure is stale");
    assert_eq!(producer.roots().count(), 0);
    assert!(
        producer.failure().is_some(),
        "the stale insert must not clear terminal failure"
    );

    {
        let mut config = config.lock().expect("config");
        config.read_failures.remove(&1);
        config
            .scripts
            .insert(1, constant_packets(0, 6, 1_000, 1_000));
    }
    producer
        .add_root(1)
        .expect("legitimate re-add after failure");
    assert!(producer.failure().is_none());
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![1]);
}

#[test]
fn a_late_open_error_for_a_failed_root_is_ignored() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.read_failures.insert(
            1,
            ReadFailure {
                after_polls: 0,
                detail: "read failure".into(),
            },
        );
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("detect read failure");
    assert!(producer.failure().is_some());
    let _ = producer.take_error();
    {
        let mut config = config.lock().expect("config");
        config.failures.insert(1, "late source open".into());
    }
    let failure = producer
        .opener()
        .open(1, None)
        .expect_err("configured late open failure");
    producer.record_open_error(failure);
    assert!(producer.take_error().is_none());
    let status = producer.status(1).expect("root 1");
    assert_eq!(status.failure_kind, Some(MixErrorKind::SourceRead));
    assert!(producer.failure().is_some());
}

#[test]
fn discard_prepared_returns_before_a_blocking_stop_finishes() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let mut producer = start(&[], &config, &opened, &stopped).expect("empty start");
    let prepared = PreparedRoot {
        root: 2,
        source: Box::new(BlockingStopSource {
            entered: entered_tx,
            release: Arc::new(Mutex::new(release_rx)),
        }),
        epoch: 0,
    };
    let (done_tx, done_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        producer.discard_prepared(prepared);
        let _ = done_tx.send(());
    });
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("discard_prepared must reach the blocking stop");
    let returned = done_rx.recv_timeout(Duration::from_secs(1)).is_ok();
    let _ = release_tx.send(());
    worker.join().expect("discard_prepared worker");
    assert!(
        returned,
        "discard_prepared must return before the source stop finishes"
    );
}

#[test]
fn prepared_root_discard_stops_outside_the_caller() {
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
        config.scripts.insert(2, constant_packets(0, 6, 0, 500));
    }
    let producer = start(&[1], &config, &opened, &stopped).expect("start");
    let prepared = producer.opener().open(2, None).expect("open root 2");
    prepared.discard();
    wait_for_stop(&stop_rx, 2);
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![1]);
}

#[test]
fn prepared_root_discard_returns_before_the_blocking_stop_finishes() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let prepared = PreparedRoot {
        root: 2,
        source: Box::new(BlockingStopSource {
            entered: entered_tx,
            release: Arc::new(Mutex::new(release_rx)),
        }),
        epoch: 0,
    };
    let (done_tx, done_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        prepared.discard();
        let _ = done_tx.send(());
    });
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("discard must reach the blocking stop");
    let returned = done_rx.recv_timeout(Duration::from_secs(1)).is_ok();
    let _ = release_tx.send(());
    worker.join().expect("discard worker");
    assert!(
        returned,
        "discard must return before the source stop finishes"
    );
}

struct BlockingStopSource {
    entered: mpsc::Sender<()>,
    release: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl CaptureSource for BlockingStopSource {
    fn poll(&mut self, _now_frame: u64) -> Option<TimedBlock> {
        None
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn stop(&mut self) {
        let _ = self.entered.send(());
        let release = self.release.lock().expect("release");
        let _ = release.recv();
    }
}

#[test]
fn discard_prepared_retires_without_inserting() {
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
        config.scripts.insert(2, constant_packets(0, 6, 0, 500));
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    let prepared = producer.opener().open(2, None).expect("open root 2");
    producer.discard_prepared(prepared);
    wait_for_stop(&stop_rx, 2);
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![1]);
}
