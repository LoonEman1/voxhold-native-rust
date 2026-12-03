//! Lifecycle tests: fades on removal, Drop retirement, re-add after terminal
//! failure, and the retire-thread fallback.

use std::{sync::mpsc, thread, time::Duration};

use super::*;

#[test]
fn removing_a_playing_root_fades_out_instead_of_clicking() {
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
    producer.next_block().expect("tick 0");
    assert!(producer.remove_root(1));

    let fade = producer.next_block().expect("fade block");
    assert!(fade[0] > 0, "the last level fades out instead of a step");
    assert_eq!(fade[RAMP_FRAMES * 2], 0);
    assert!(
        fade[RAMP_FRAMES * 2..].iter().all(|sample| *sample == 0),
        "the fade ends in silence"
    );
}

#[test]
fn dropping_the_producer_retires_active_sources() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    let (stop_tx, stop_rx) = mpsc::channel();
    {
        let mut config = config.lock().expect("config");
        config.stop_events = Some(stop_tx);
        config
            .scripts
            .insert(1, constant_packets(0, 3, 1_000, 1_000));
    }
    let producer = start(&[1], &config, &opened, &stopped).expect("start");
    drop(producer);
    wait_for_stop(&stop_rx, 1);
}

#[test]
fn a_failed_root_can_be_added_again_after_terminal_failure() {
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
                detail: "временный сбой".into(),
            },
        );
    }
    let mut producer = start(&[1], &config, &opened, &stopped).expect("start");
    producer.next_block().expect("tick 0");
    assert!(
        producer.failure().is_some(),
        "the only root failed before audio"
    );

    {
        let mut config = config.lock().expect("config");
        config.read_failures.remove(&1);
        config
            .scripts
            .insert(1, constant_packets(0, 2, 1_000, 1_000));
    }
    producer.add_root(1).expect("re-add after terminal failure");
    assert!(producer.failure().is_none());
    let block = producer.next_block().expect("tick 1");
    assert_eq!(block[(RAMP_FRAMES + 1) * 2], 1_000);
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
    producer.next_block().expect("next tick");
}

#[test]
fn the_retirer_fallback_releases_sources_when_the_thread_is_unavailable() {
    let (tx, rx) = mpsc::channel();
    {
        let mut retirer = Retirer {
            sender: None,
            fallback: Vec::new(),
        };
        retirer.retire(Box::new(DropProbeSource { signal: Some(tx) }));
        assert!(rx.try_recv().is_err(), "the fallback still owns it");
    }
    rx.recv_timeout(Duration::from_secs(2))
        .expect("fallback must release the source when dropped");
}

#[test]
fn a_panicking_stop_and_drop_do_not_kill_the_retire_thread() {
    let (tx, rx) = mpsc::channel();
    let mut retirer = Retirer::new();
    retirer.retire(Box::new(PanicStopAndDropSource));
    retirer.retire(Box::new(SignalStopSource { signal: tx }));
    rx.recv_timeout(Duration::from_secs(2))
        .expect("a later source must still be stopped");
}

struct PanicStopAndDropSource;

impl CaptureSource for PanicStopAndDropSource {
    fn poll(&mut self, _now_frame: u64) -> Option<TimedBlock> {
        None
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn stop(&mut self) {
        panic!("intentional retire stop panic");
    }
}

impl Drop for PanicStopAndDropSource {
    fn drop(&mut self) {
        panic!("intentional retire drop panic");
    }
}

struct SignalStopSource {
    signal: mpsc::Sender<()>,
}

impl CaptureSource for SignalStopSource {
    fn poll(&mut self, _now_frame: u64) -> Option<TimedBlock> {
        None
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn stop(&mut self) {
        let _ = self.signal.send(());
    }
}

struct DropProbeSource {
    signal: Option<mpsc::Sender<()>>,
}

impl CaptureSource for DropProbeSource {
    fn poll(&mut self, _now_frame: u64) -> Option<TimedBlock> {
        None
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn stop(&mut self) {}
}

impl Drop for DropProbeSource {
    fn drop(&mut self) {
        if let Some(signal) = self.signal.take() {
            let _ = signal.send(());
        }
    }
}
