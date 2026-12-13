//! ADM fallback/resume tests with an injected playout implementation.
//!
//! These drive the real `Session::engage_adm_fallback` and `resume_playout`
//! paths, including `set_playout`, device select and start, without opening
//! Windows audio.

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

use super::tests::{always_open_broken_sink, good_sink, output_device, wait_until_dead};
use super::*;
use crate::voice::output::{AdmFallbackOutcome, apply_adm_fallback};
use crate::voice::platform::AdmPlayout;

#[derive(Clone, Default)]
struct FakeState {
    running: bool,
    selected: Option<u16>,
    set_playout: bool,
    set_playout_before_select: bool,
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

    fn adm_default(&self, _communications: bool) -> Option<u16> {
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

    fn adm_set_playout(&self, enabled: bool) {
        let mut state = self.state.lock().unwrap();
        if enabled {
            state.set_playout = true;
            if state.selects.is_empty() {
                state.set_playout_before_select = true;
            }
        }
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
    let outcome = apply_adm_fallback(&*adm, Some("ep-ok"), true);
    assert_eq!(
        outcome,
        AdmFallbackOutcome {
            applied: Some("ep-ok".into()),
            started: true,
        }
    );
    let state = adm.snapshot();
    assert!(state.set_playout);
    assert!(
        !state.set_playout_before_select,
        "selected endpoint must be configured before SwitchPlayoutMode enables platform ADM"
    );
    assert_eq!(state.selects, [1]);
    assert_eq!(state.starts, 1);
    assert!(state.running);
}

#[test]
fn a_failed_selected_start_reports_the_default_not_the_selection() {
    let adm = FakeAdm::with(None, Some(1), Some(0));
    let outcome = apply_adm_fallback(&*adm, Some("ep-ok"), true);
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
    let outcome = apply_adm_fallback(&*adm, Some("ep-ok"), true);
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
    let outcome = apply_adm_fallback(&*adm, Some("ep-fail"), true);
    assert_eq!(outcome.applied, None);
    assert!(outcome.started);
    assert_eq!(adm.snapshot().selects, [2, 0]);
}

#[test]
fn a_missing_selection_plays_and_reports_the_default() {
    let adm = FakeAdm::new();
    let outcome = apply_adm_fallback(&*adm, Some("gone"), true);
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
    let outcome = apply_adm_fallback(&*adm, Some("gone"), true);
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

/// Records every index handed to the sink factory so a test can prove which
/// device was opened without hardware.
fn recording_factory(
    writes: Arc<Mutex<Vec<Vec<i16>>>>,
    fail_index: Option<u32>,
) -> (Arc<OpenSink>, Arc<Mutex<Vec<u32>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let worker_calls = calls.clone();
    let open: OpenSink = Box::new(move |index, _rate| {
        worker_calls.lock().unwrap().push(index);
        if fail_index == Some(index) {
            Err("fake device open failed".into())
        } else {
            Ok(good_sink(writes.clone()))
        }
    });
    (Arc::new(open), calls)
}

#[tokio::test]
async fn a_successful_switch_updates_the_reported_applied_endpoint() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, _calls) = recording_factory(writes, None);
    let devices: Arc<DeviceList> = Arc::new(|| {
        vec![
            output_device(0, "Old", Some("endpoint-old")),
            output_device(1, "New", Some("endpoint-new")),
        ]
    });
    let playout = Playout::start_with_devices(Some("endpoint-old"), devices, open.clone())
        .expect("the old device opens");
    let mut session = Session::test_headless(open).adopt_initial_playout(Some(playout));
    session.output = OutputState::new(Some("endpoint-old".into()));
    let events = session.events.clone();

    let result = session.switch_playout("endpoint-new", &events);

    assert!(result.switched);
    assert_eq!(result.applied.as_deref(), Some("endpoint-new"));
    assert_eq!(
        session.playout.as_ref().unwrap().applied().as_deref(),
        Some("endpoint-new"),
        "the mixer reports the sink that is current after the switch"
    );
}

#[tokio::test]
async fn a_duplicate_legacy_switch_reports_the_reason_without_reopening() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, calls) = recording_factory(writes, None);
    let devices: Arc<DeviceList> = Arc::new(|| {
        vec![
            output_device(0, "Speakers", Some("endpoint-a")),
            output_device(1, "Speakers", Some("endpoint-b")),
        ]
    });
    let playout = Playout::start_with_devices(Some("endpoint-a"), devices, open.clone())
        .expect("the exact endpoint opens");
    let mut session = Session::test_headless(open).adopt_initial_playout(Some(playout));
    session.output = OutputState::new(Some("endpoint-a".into()));
    let events = session.events.clone();
    let opened = calls.lock().unwrap().len();

    let result = session.switch_playout("0:Speakers", &events);

    assert!(!result.switched, "two devices still own the short name");
    assert!(result.audible, "the old output keeps playing");
    assert_eq!(result.applied.as_deref(), Some("endpoint-a"));
    assert_eq!(
        result.reason,
        Some(crate::voice::winmm_out::OUTPUT_NAME_AMBIGUOUS),
        "the duplicate-name cause reaches the notice"
    );
    assert_eq!(calls.lock().unwrap().len(), opened);
}

#[tokio::test]
async fn a_failed_switch_keeps_the_working_output_and_reports_the_old_device() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, calls) = recording_factory(writes, Some(1));
    let devices: Arc<DeviceList> = Arc::new(|| {
        vec![
            output_device(0, "Old speakers", Some("endpoint-old")),
            output_device(1, "New speakers", Some("endpoint-new")),
        ]
    });
    let playout = Playout::start_with_devices(Some("endpoint-old"), devices, open.clone())
        .expect("the old device opens");
    assert_eq!(playout.applied().as_deref(), Some("endpoint-old"));
    let mut session = Session::test_headless(open).adopt_initial_playout(Some(playout));
    session.output = OutputState::new(Some("endpoint-old".into()));
    let events = session.events.clone();

    let result = session.switch_playout("endpoint-new", &events);

    assert!(!result.switched, "the new device failed to open");
    assert!(result.audible, "the old sink is still running");
    assert_eq!(
        result.applied.as_deref(),
        Some("endpoint-old"),
        "the event must report the device that is actually audible"
    );
    assert!(session.playout.as_ref().is_some_and(Playout::running));
    assert_eq!(
        &*calls.lock().unwrap(),
        &[0, 1],
        "the old sink is not closed and the new index is tried once"
    );
}

#[test]
fn a_removed_selection_opens_the_default_instead_of_a_guessed_index() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, calls) = recording_factory(writes, None);
    let devices: Arc<DeviceList> = Arc::new(|| Vec::new());
    let playout = Playout::start_with_devices(Some("endpoint-gone"), devices, open)
        .expect("the default opens");
    assert_eq!(playout.applied(), None);
    assert!(playout.selection_error().is_some());
    assert_eq!(
        &*calls.lock().unwrap(),
        &[WAVE_MAPPER],
        "a missing selection falls back to WAVE_MAPPER, not index 0"
    );
}

#[test]
fn an_empty_selection_resolves_the_windows_default() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, calls) = recording_factory(writes, None);
    let devices: Arc<DeviceList> = Arc::new(|| vec![output_device(0, "Speakers", None)]);
    let playout =
        Playout::start_with_devices(Some(""), devices, open).expect("the Windows default opens");
    assert_eq!(playout.applied(), None);
    assert!(playout.selection_error().is_none());
    assert_eq!(&*calls.lock().unwrap(), &[WAVE_MAPPER]);
}

#[tokio::test]
async fn repeated_legacy_states_do_not_reopen_the_already_applied_output() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, calls) = recording_factory(writes, None);
    let devices: Arc<DeviceList> =
        Arc::new(|| vec![output_device(0, "Speakers", Some("spk-guid"))]);
    let playout = Playout::start_with_devices(Some("0:Speakers"), devices, open.clone())
        .expect("the legacy id migrates and opens");
    assert_eq!(playout.applied().as_deref(), Some("spk-guid"));
    let serial = playout.serial();
    let mut session = Session::test_headless(open).adopt_initial_playout(Some(playout));
    session.output = OutputState::new(Some("spk-guid".into()));
    let events = session.events.clone();
    let opened = calls.lock().unwrap().len();

    // A PTT/mute/settings State carries the saved legacy string every time.
    for _ in 0..3 {
        let result = session.switch_playout("0:Speakers", &events);
        assert!(result.switched, "the endpoint is already applied");
        assert_eq!(result.applied.as_deref(), Some("spk-guid"));
    }

    assert_eq!(
        calls.lock().unwrap().len(),
        opened,
        "the same sink must not be reopened or reset by a repeated State"
    );
    assert_eq!(session.playout.as_ref().unwrap().serial(), serial);
}

#[tokio::test]
async fn an_initial_removed_selection_is_reported_and_cleared() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, _calls) = recording_factory(writes, None);
    let devices: Arc<DeviceList> = Arc::new(|| Vec::new());
    let playout = Playout::start_with_devices(Some("endpoint-gone"), devices, open.clone())
        .expect("the default opens");
    let session = Session::test_headless(open).adopt_initial_playout(Some(playout));
    assert_eq!(
        session.controls.output, None,
        "the stale selection is cleared"
    );
    assert_eq!(session.output.selected, None);
    assert_eq!(session.output.applied, None);
    assert!(session.output.working, "the default path is audible");

    let events = session.events.clone();
    let (mut errors, mut outputs) = (0, Vec::new());
    while let Some(event) = events.poll(Duration::ZERO) {
        match event {
            Event::DeviceError { .. } => errors += 1,
            Event::Output {
                applied,
                audible,
                working,
                ..
            } => outputs.push((applied, audible, working)),
            _ => {}
        }
    }
    assert_eq!(errors, 1, "one notice for the initial fallback");
    assert_eq!(
        outputs,
        vec![(None, true, true)],
        "the report names the applied default, not the saved device"
    );
}

#[tokio::test]
async fn resume_after_a_removed_selection_does_not_reopen_its_old_index() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, calls) = recording_factory(writes, None);
    let devices: Arc<DeviceList> =
        Arc::new(|| vec![output_device(3, "Removed", Some("endpoint-removed"))]);
    let playout = Playout::start_with_devices(Some("endpoint-removed"), devices, open.clone())
        .expect("the saved device opens");
    let mut session = Session::test_headless(open).adopt_initial_playout(Some(playout));
    let events = session.events.clone();
    session.output = OutputState::new(Some("endpoint-removed".into()));
    session.controls.output = Some("endpoint-removed".into());
    session.suspend_playout(&events);
    // The device is gone now: the resume must resolve the default, not keep the
    // old numeric index or claim the removed endpoint.
    session.output.request(Some("endpoint-gone".into()));
    session.controls.output = Some("endpoint-gone".into());

    session.resume_playout(&events);

    assert_eq!(
        calls.lock().unwrap().last(),
        Some(&WAVE_MAPPER),
        "a removed selection is not reopened by its stale index"
    );
    assert_eq!(session.controls.output, None);
    assert_eq!(session.output.selected, None);
}

#[tokio::test]
async fn the_adm_fallback_and_a_resume_never_reopen_a_removed_selection() {
    let (open, calls) = always_open_broken_sink();
    let playout = Playout::start_with(None, open.clone()).expect("opens");
    let mut session = Session::test_headless(open).adopt_initial_playout(Some(playout));
    let events = session.events.clone();
    session.output = OutputState::new(Some("endpoint-gone".into()));
    let now = Instant::now();
    for _ in 0..4 {
        session.playout_attempts.record_failure(now);
    }
    session.playout.as_ref().unwrap().test_stop();
    wait_until_dead(session.playout.as_ref().unwrap());
    session.tick_playout(&events);
    assert_eq!(session.playout_attempts.phase(), PlayoutPhase::AdmFallback);
    assert_eq!(
        session.controls.output, None,
        "the ADM fallback did not keep the missing device as applied"
    );
    assert_eq!(session.output.applied, None);
    let mut last_output = None;
    while let Some(event) = events.poll(Duration::ZERO) {
        if let Event::Output {
            applied,
            audible,
            working,
            ..
        } = event
        {
            last_output = Some((applied, audible, working));
        }
    }
    assert_eq!(
        last_output,
        Some((None, false, false)),
        "the fallback reports the default instead of the missing device"
    );
    let opened = calls.load(Ordering::SeqCst);
    session.resume_playout(&events);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        opened,
        "the ADM fallback and its resume do not reopen the removed device"
    );
}

#[test]
fn adm_proxy_auto_start_on_set_playout_avoids_double_start_failure() {
    struct AutoStartAdm {
        running: Mutex<bool>,
        starts: Mutex<u32>,
        selected: Mutex<Option<u16>>,
        comm_flags: Mutex<Vec<bool>>,
    }

    impl AdmPlayout for AutoStartAdm {
        fn adm_resolve(&self, id: &str) -> Option<u16> {
            (id == "ep-headphones").then_some(2)
        }
        fn adm_default(&self, communications: bool) -> Option<u16> {
            self.comm_flags.lock().unwrap().push(communications);
            Some(0)
        }
        fn adm_device_id(&self, index: u16) -> Option<String> {
            (index == 2).then(|| "ep-headphones".to_owned())
        }
        fn adm_set_playout(&self, enabled: bool) {
            if enabled {
                // Simulate `AdmProxy::SwitchPlayoutMode` starting `platform_adm_`
                // immediately when `playing_ == true`.
                *self.running.lock().unwrap() = true;
            }
        }
        fn adm_select(&self, index: u16) -> bool {
            *self.running.lock().unwrap() = false;
            *self.selected.lock().unwrap() = Some(index);
            true
        }
        fn adm_start(&self) -> bool {
            *self.starts.lock().unwrap() += 1;
            // Double-start on an already running AudioDeviceWindowsCore fails!
            false
        }
        fn adm_stop(&self) -> bool {
            *self.running.lock().unwrap() = false;
            true
        }
        fn adm_running(&self) -> bool {
            *self.running.lock().unwrap()
        }
    }

    let adm = AutoStartAdm {
        running: Mutex::new(false),
        starts: Mutex::new(0),
        selected: Mutex::new(None),
        comm_flags: Mutex::new(Vec::new()),
    };
    let outcome = apply_adm_fallback(&adm, Some("ep-headphones"), true);
    assert_eq!(
        outcome,
        AdmFallbackOutcome {
            applied: Some("ep-headphones".into()),
            started: true,
        }
    );
    assert_eq!(
        *adm.starts.lock().unwrap(),
        0,
        "must not call InitPlayout/StartPlayout twice when SwitchPlayoutMode already started"
    );

    // Also verify missing selection forwards `communications` role flag.
    let _ = apply_adm_fallback(&adm, Some("missing"), true);
    let _ = apply_adm_fallback(&adm, Some("missing"), false);
    assert_eq!(*adm.comm_flags.lock().unwrap(), vec![true, false]);
}

#[tokio::test]
async fn default_endpoint_hotplug_migrates_room_playout_on_ecommunications_change() {
    use std::sync::atomic::AtomicU64;

    let open_calls = Arc::new(AtomicU64::new(0));
    let worker_calls = open_calls.clone();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let open: Arc<OpenSink> = Arc::new(Box::new(move |_index, _rate| {
        worker_calls.fetch_add(1, Ordering::SeqCst);
        Ok(good_sink(writes.clone()))
    }));
    let default_guid = Arc::new(Mutex::new("ep-speakers".to_owned()));
    let worker_guid = default_guid.clone();
    let gen_counter = Arc::new(AtomicU64::new(1));
    let worker_gen = gen_counter.clone();

    let playout = Playout::start_with(None, open.clone()).expect("opens");
    let mut session = Session::test_headless(open).adopt_initial_playout(Some(playout));
    session.default_endpoint = Arc::new(move |input, comm| {
        assert!(comm, "room voice must query eCommunications");
        (!input).then(|| worker_guid.lock().unwrap().clone())
    });
    session.default_endpoint_gen = Arc::new(move || worker_gen.load(Ordering::Acquire));
    session.active_default_output_guid = Some("ep-speakers".to_owned());
    session.endpoint_gen = 1;
    let initial_opens = open_calls.load(Ordering::SeqCst);

    // Plugging in USB headphones changes Windows eCommunications default.
    *default_guid.lock().unwrap() = "ep-usb-headset".to_owned();
    gen_counter.fetch_add(1, Ordering::Release);
    let events = session.events.clone();
    session.check_devices(&events);

    assert_eq!(
        open_calls.load(Ordering::SeqCst),
        initial_opens + 1,
        "room playout must reopen onto the new eCommunications default"
    );
    assert_eq!(
        session.active_default_output_guid.as_deref(),
        Some("ep-usb-headset")
    );
    assert_eq!(session.output.applied, None);
}
