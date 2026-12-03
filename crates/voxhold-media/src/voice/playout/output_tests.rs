//! ADM fallback/resume tests with an injected playout implementation.
//!
//! These drive the real `Session::engage_adm_fallback` and `resume_playout`
//! paths, including `set_playout`, device select and start, without opening
//! Windows audio.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::*;
use crate::voice::output::{AdmFallbackOutcome, apply_adm_fallback};
use crate::voice::platform::AdmPlayout;

#[derive(Clone, Default)]
struct FakeState {
    running: bool,
    selected: Option<u16>,
    set_playout: bool,
    selects: Vec<u16>,
    starts: u32,
    stops: u32,
    fail_select: Option<u16>,
    fail_start: Option<u16>,
}

struct FakeAdm {
    state: Mutex<FakeState>,
    default: Option<u16>,
}

impl FakeAdm {
    fn new() -> Arc<Self> {
        Self::with(None, None, Some(0))
    }

    fn with(fail_select: Option<u16>, fail_start: Option<u16>, default: Option<u16>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeState {
                fail_select,
                fail_start,
                ..FakeState::default()
            }),
            default,
        })
    }

    fn snapshot(&self) -> FakeState {
        self.state.lock().unwrap().clone()
    }
}

impl AdmPlayout for FakeAdm {
    fn adm_resolve(&self, id: &str) -> Option<u16> {
        match id {
            "ep-ok" => Some(1),
            "ep-fail" => Some(2),
            _ => None,
        }
    }

    fn adm_default(&self) -> Option<u16> {
        self.default
    }

    fn adm_device_id(&self, index: u16) -> Option<String> {
        match index {
            0 => Some("default-guid".into()),
            1 => Some("ep-ok".into()),
            2 => Some("ep-fail".into()),
            _ => None,
        }
    }

    fn adm_set_playout(&self, _enabled: bool) {
        self.state.lock().unwrap().set_playout = true;
    }

    fn adm_select(&self, index: u16) -> bool {
        let mut state = self.state.lock().unwrap();
        state.selects.push(index);
        if state.fail_select == Some(index) {
            return false;
        }
        state.selected = Some(index);
        true
    }

    fn adm_start(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        state.starts = state.starts.saturating_add(1);
        if state.fail_start == Some(state.selected.unwrap_or(u16::MAX)) {
            // A failed switch can leave the previous ADM path running.
            return false;
        }
        state.running = true;
        true
    }

    fn adm_stop(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        state.stops = state.stops.saturating_add(1);
        state.running = false;
        true
    }

    fn adm_running(&self) -> bool {
        self.state.lock().unwrap().running
    }
}

struct DeadSink;

impl Sink for DeadSink {
    fn writable(&self) -> bool {
        false
    }

    fn write(&mut self, _block: &[i16]) -> bool {
        false
    }

    fn failed(&self) -> bool {
        true
    }

    fn buffered_blocks(&self) -> u16 {
        0
    }

    fn close(&mut self) {}
}

fn broken_factory() -> Arc<OpenSink> {
    Arc::new(Box::new(|_index, _rate| {
        Ok(Box::new(DeadSink) as Box<dyn Sink>)
    }))
}

fn fallback_session(
    adm: Arc<FakeAdm>,
    selected: Option<&str>,
) -> (Session, Arc<Events>, Arc<FakeAdm>) {
    let open = broken_factory();
    let playout = Playout::start_with(None, open.clone()).expect("the broken sink opens");
    let mut session = Session::test_headless(open).adopt_initial_playout(Some(playout));
    session.test_no_adm = false;
    session.test_adm = Some(adm.clone());
    if let Some(selected) = selected {
        session.output = OutputState::new(Some(selected.into()));
    }
    let events = session.events.clone();
    let now = Instant::now();
    for _ in 0..4 {
        session.playout_attempts.record_failure(now);
    }
    session.playout.as_ref().unwrap().test_stop();
    let deadline = Instant::now() + Duration::from_secs(2);
    while session.playout.as_ref().is_some_and(Playout::running) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    session.tick_playout(&events);
    (session, events, adm)
}

fn last_output(events: &Events) -> Option<(Option<String>, bool, bool)> {
    let mut last = None;
    while let Some(event) = events.poll(Duration::ZERO) {
        if let Event::Output {
            applied,
            audible,
            working,
            ..
        } = event
        {
            last = Some((applied, audible, working));
        }
    }
    last
}

#[test]
fn a_selected_adm_output_is_selected_and_started() {
    let adm = FakeAdm::new();
    let outcome = apply_adm_fallback(&*adm, Some("ep-ok"));
    assert_eq!(
        outcome,
        AdmFallbackOutcome {
            applied: Some("ep-ok".into()),
            started: true,
        }
    );
    let state = adm.snapshot();
    assert!(state.set_playout);
    assert_eq!(state.selects, [1]);
    assert_eq!(state.starts, 1);
    assert!(state.running);
}

#[test]
fn a_failed_selected_start_reports_the_default_not_the_selection() {
    let adm = FakeAdm::with(None, Some(1), Some(0));
    let outcome = apply_adm_fallback(&*adm, Some("ep-ok"));
    assert_eq!(
        outcome,
        AdmFallbackOutcome {
            applied: None,
            started: true,
        },
        "the default started, so the selected endpoint must not be claimed"
    );
    let state = adm.snapshot();
    assert_eq!(state.selects, [1, 0], "selected first, then the default");
    assert_eq!(state.starts, 2);
}

#[test]
fn a_failed_selected_start_stops_a_running_adm_before_the_default() {
    let adm = FakeAdm::new();
    {
        let mut state = adm.state.lock().unwrap();
        state.running = true;
        state.selected = Some(1);
        state.fail_start = Some(1);
    }
    let outcome = apply_adm_fallback(&*adm, Some("ep-ok"));
    assert_eq!(
        outcome,
        AdmFallbackOutcome {
            applied: None,
            started: true,
        }
    );
    let state = adm.snapshot();
    assert_eq!(state.stops, 1, "the still-running selected path is stopped");
    assert_eq!(state.selects, [1, 0]);
    assert_eq!(state.starts, 2);
}

#[test]
fn a_failed_selected_apply_also_falls_back_to_the_default() {
    let adm = FakeAdm::with(Some(2), None, Some(0));
    let outcome = apply_adm_fallback(&*adm, Some("ep-fail"));
    assert_eq!(outcome.applied, None);
    assert!(outcome.started);
    assert_eq!(adm.snapshot().selects, [2, 0]);
}

#[test]
fn a_missing_selection_plays_and_reports_the_default() {
    let adm = FakeAdm::new();
    let outcome = apply_adm_fallback(&*adm, Some("gone"));
    assert_eq!(
        outcome,
        AdmFallbackOutcome {
            applied: None,
            started: true,
        }
    );
    assert_eq!(adm.snapshot().selects, [0]);
}

#[test]
fn a_missing_default_does_not_guess_index_zero() {
    let adm = FakeAdm::with(None, None, None);
    let outcome = apply_adm_fallback(&*adm, Some("gone"));
    assert!(!outcome.started);
    assert!(
        adm.snapshot().selects.is_empty(),
        "no index is guessed when the default GUID is missing"
    );
}

#[tokio::test]
async fn the_session_fallback_reports_the_default_after_a_failed_selected_start() {
    let (session, events, _adm) =
        fallback_session(FakeAdm::with(None, Some(1), Some(0)), Some("ep-ok"));
    assert_eq!(session.output.applied, None);
    assert_eq!(session.controls.output, None);
    assert_eq!(last_output(&events), Some((None, true, true)));
}

#[tokio::test]
async fn the_session_fallback_reports_the_selected_endpoint_when_it_starts() {
    let (session, events, _adm) = fallback_session(FakeAdm::new(), Some("ep-ok"));
    assert_eq!(session.output.applied.as_deref(), Some("ep-ok"));
    assert_eq!(session.controls.output.as_deref(), Some("ep-ok"));
    assert_eq!(
        last_output(&events),
        Some((Some("ep-ok".into()), true, true))
    );
}

#[tokio::test]
async fn the_session_fallback_clears_a_missing_selection() {
    let (session, events, _adm) = fallback_session(FakeAdm::new(), Some("gone"));
    assert_eq!(session.output.applied, None);
    assert_eq!(session.controls.output, None);
    assert_eq!(last_output(&events), Some((None, true, true)));
}

#[tokio::test]
async fn a_fallback_that_cannot_start_marks_the_output_not_working() {
    let (session, events, _adm) =
        fallback_session(FakeAdm::with(None, Some(1), None), Some("ep-ok"));
    assert_eq!(session.output.applied, None);
    assert!(!session.output.working, "a failed start is not applied");
    assert_eq!(session.controls.output, None);
    assert_eq!(last_output(&events), Some((None, false, false)));
}

#[tokio::test]
async fn resume_after_suspend_reapplies_the_adm_output() {
    let (mut session, events, adm) = fallback_session(FakeAdm::new(), Some("ep-ok"));
    let before = adm.snapshot().starts;
    session.suspend_playout(&events);
    session.resume_playout(&events);
    let state = adm.snapshot();
    assert_eq!(state.starts, before + 1, "resume re-runs apply and start");
    assert_eq!(session.output.applied.as_deref(), Some("ep-ok"));
    assert_eq!(session.controls.output.as_deref(), Some("ep-ok"));
    assert_eq!(
        last_output(&events),
        Some((Some("ep-ok".into()), true, true))
    );
}

#[tokio::test]
async fn resume_after_a_selected_start_failure_reports_the_default() {
    let (mut session, events, adm) = fallback_session(FakeAdm::new(), Some("ep-ok"));
    {
        let mut state = adm.state.lock().unwrap();
        state.running = true;
        state.fail_start = Some(1);
    }
    session.suspend_playout(&events);
    session.resume_playout(&events);
    assert_eq!(session.output.applied, None);
    assert!(session.output.working, "the default did start");
    assert_eq!(session.controls.output, None);
    assert_eq!(last_output(&events), Some((None, true, true)));
}
