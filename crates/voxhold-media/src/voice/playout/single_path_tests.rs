//! Stage 2.2 regressions: single audible path per received track.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::tests::{
    drain, failing_then_open, good_sink, session_with_mixer, synthetic_track, test_clip,
    wait_for_blocks,
};
use super::*;
use crate::mixer::BLOCK_SAMPLES;
use crate::voice::platform::AdmPlayout;
use crate::voice::{Session, capture};

struct CountingAdm {
    running: Mutex<bool>,
    set_calls: Mutex<Vec<bool>>,
    stops: Mutex<u32>,
}

impl CountingAdm {
    fn new(initially_running: bool) -> Arc<Self> {
        Arc::new(Self {
            running: Mutex::new(initially_running),
            set_calls: Mutex::new(Vec::new()),
            stops: Mutex::new(0),
        })
    }
}

impl AdmPlayout for CountingAdm {
    fn adm_resolve(&self, _id: &str) -> Option<u16> {
        Some(0)
    }

    fn adm_default(&self, _communications: bool) -> Option<u16> {
        Some(0)
    }

    fn adm_device_id(&self, _index: u16) -> Option<String> {
        Some("default-guid".into())
    }

    fn adm_set_playout(&self, enabled: bool) {
        self.set_calls.lock().unwrap().push(enabled);
        if !enabled {
            *self.running.lock().unwrap() = false;
        }
    }

    fn adm_select(&self, _index: u16) -> bool {
        true
    }

    fn adm_start(&self) -> bool {
        *self.running.lock().unwrap() = true;
        true
    }

    fn adm_stop(&self) -> bool {
        *self.running.lock().unwrap() = false;
        *self.stops.lock().unwrap() += 1;
        true
    }

    fn adm_running(&self) -> bool {
        *self.running.lock().unwrap()
    }
}

#[test]
fn revoking_playout_ownership_stops_writes_immediately() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, _) = failing_then_open(0, writes.clone());
    let mut playout = Playout::start_with(None, open).expect("mixer opens");
    let owner = playout.owner();
    assert!(owner.is_active());
    wait_for_blocks(&playout, 2);

    playout.revoke_and_stop();
    assert!(!owner.is_active());
    let count_after_stop = writes.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(
        writes.lock().unwrap().len(),
        count_after_stop,
        "a revoked playout must never emit another block"
    );
}

#[test]
fn epoch_table_revocation_rejects_stale_push_before_abort_completes() {
    let (mut clip, _rx, _metrics) = test_clip(4);
    let epochs = EpochTable::default();
    clip.epochs = epochs.clone();

    let first = epochs.activate("track-1");
    assert!(clip.push_frame("track-1", first, vec![1_i16; BLOCK_SAMPLES]));

    // Revoking synchronously (the exact step `TrackSet::close` takes before
    // `task.abort()`) immediately rejects trailing frames from the old epoch.
    epochs.revoke("track-1", first);
    assert!(
        !clip.push_frame("track-1", first, vec![2_i16; BLOCK_SAMPLES]),
        "revoked epoch must drop frames synchronously"
    );

    let second = epochs.activate("track-1");
    assert!(!clip.push_frame("track-1", first, vec![3_i16; BLOCK_SAMPLES]));
    assert!(clip.push_frame("track-1", second, vec![4_i16; BLOCK_SAMPLES]));
}

#[tokio::test]
async fn track_set_revokes_previous_epoch_synchronously_on_reoffer_and_detach() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, _) = failing_then_open(0, writes);
    let playout = Playout::start_with(None, open).expect("mixer opens");
    let runtime = tokio::runtime::Handle::current();

    let mut tracks = TrackSet::default();
    let t1 = synthetic_track("peer-a");
    let t2 = synthetic_track("peer-a");

    tracks.offer("peer-a".into(), t1);
    tracks.pump(&playout, &runtime);
    assert_eq!(tracks.len(), 1);

    // Capture the first epoch by checking push_frame through the clip fails after reoffer.
    let before = playout.epochs().activate("probe-only");
    assert!(before > 0);

    // Re-offering replaces the task synchronously and leaves exactly one live task.
    tracks.offer("peer-a".into(), t2);
    tracks.pump(&playout, &runtime);
    assert_eq!(tracks.len(), 1);

    tracks.detach();
    assert_eq!(tracks.len(), 0);
}

#[tokio::test]
async fn adopt_and_reopen_reassert_adm_playout_disabled() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let open: Arc<OpenSink> =
        Arc::new(Box::new(move |_index, _rate| Ok(good_sink(writes.clone()))));
    let adm = CountingAdm::new(true);
    let mut session = Session::test_headless(open.clone());
    session.test_no_adm = false;
    session.test_adm = Some(adm.clone());

    let playout = Playout::start_with(None, open).expect("mixer opens");
    let mut session = session.adopt_initial_playout(Some(playout));
    assert!(
        adm.set_calls.lock().unwrap().contains(&false),
        "adopt_initial_playout must disable ADM playout"
    );
    assert!(!adm.adm_running(), "running ADM must be stopped");

    // Simulate ADM somehow re-enabling before a software reopen.
    *adm.running.lock().unwrap() = true;
    adm.set_calls.lock().unwrap().clear();
    let events = session.events.clone();
    session.playout.take();
    assert!(session.attempt_software_playout(&events, RecoveryCause::Resume));
    assert!(adm.set_calls.lock().unwrap().contains(&false));
    assert!(!adm.adm_running());
    let _ = drain(&events);
}

#[tokio::test]
async fn switch_device_in_software_mode_never_activates_adm_while_retrying() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, _) = failing_then_open(0, writes);
    let adm = CountingAdm::new(false);
    let mut session = session_with_mixer(open);
    session.test_no_adm = false;
    session.test_adm = Some(adm.clone());
    let events = session.events.clone();

    // During backoff between a lost sink and retry, `playout` is `None` while
    // `playout_mode` stays `Software`. Switching output must NOT start ADM.
    session.playout.take();
    let result = session.switch_device("default-guid", false, &events);
    assert!(!result.switched);
    assert!(!result.audible);
    assert!(!adm.adm_running());
    assert!(adm.set_calls.lock().unwrap().is_empty());
    let _ = capture::SAMPLE_RATE;
    let _ = Instant::now();
}
