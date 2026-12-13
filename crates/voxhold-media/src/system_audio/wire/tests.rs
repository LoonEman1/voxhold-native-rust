//! Tests for the publication wiring: known roles, plan resolution and the
//! explicit window/device routes. No real device or COM is opened.

use std::sync::{Arc, Mutex};

use super::*;
use crate::screen_capture::{ScreenSource, SourceKind};
use crate::system_audio::{
    BLOCK_SAMPLES,
    enumerator::{RawSession, RoleMap, snapshot},
    mix::{CaptureSource, SourceOpenError},
    plan::{AudioSessionSnapshot, SessionState},
    process_tree::{ProcessNode, ProcessTree},
    timeline::{BlockClock, TimedBlock},
};

fn node(pid: u32, parent: u32, image: Option<&str>, creation_time: Option<u64>) -> ProcessNode {
    ProcessNode {
        pid,
        parent,
        image_name: image.map(str::to_owned),
        creation_time,
    }
}

fn raw(instance_id: u64, pid: u32, image: Option<&str>) -> RawSession {
    RawSession {
        endpoint_id: "endpoint".into(),
        instance_id,
        pid,
        state: SessionState::Active,
        is_system_sounds: false,
        image_name: image.map(str::to_owned),
    }
}

fn snapshot_of(raws: &[RawSession], tree: ProcessTree) -> CaptureSnapshot {
    let roles = RoleMap::from_raw_sessions(raws, &tree);
    let sessions = raws
        .iter()
        .map(|session| snapshot(session, &tree, &roles))
        .collect();
    CaptureSnapshot { tree, sessions }
}

fn local_node() -> ProcessNode {
    node(999, 0, Some("voxhold-native-rust.exe"), Some(1))
}

fn monitor_source() -> ScreenSource {
    ScreenSource {
        id: 1,
        kind: SourceKind::Monitor,
        title: "Экран 1".into(),
        display_id: -1,
        width: 1920,
        height: 1080,
        monitor: None,
    }
}

fn window_source() -> ScreenSource {
    ScreenSource {
        id: 0x1234,
        kind: SourceKind::Window,
        title: "Демонстрация".into(),
        display_id: -1,
        width: 1280,
        height: 720,
        monitor: None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Scope(CaptureScope),
    Monitor,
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

struct RecordingFactory {
    opened: Arc<Mutex<Vec<u32>>>,
}

impl CaptureSourceFactory for RecordingFactory {
    fn open(
        &mut self,
        root: u32,
        _clock: BlockClock,
        _session: Option<&AudioSessionSnapshot>,
    ) -> Result<Box<dyn CaptureSource>, SourceOpenError> {
        self.opened.lock().expect("open log").push(root);
        Ok(Box::new(SilentSource))
    }
}

struct SilentProducer;

impl AudioProducer for SilentProducer {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        Some(vec![0; BLOCK_SAMPLES])
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn dropped(&self) -> u64 {
        0
    }
}

struct FakePlatform {
    calls: Arc<Mutex<Vec<Call>>>,
    opens: Arc<Mutex<Vec<u32>>>,
    plan: CapturePlan,
}

impl FakePlatform {
    fn new(plan: CapturePlan) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            opens: Arc::new(Mutex::new(Vec::new())),
            plan,
        }
    }
}

impl AudioPlatform for FakePlatform {
    fn open_scope(&self, scope: CaptureScope) -> Result<Box<dyn AudioProducer>, String> {
        self.calls.lock().expect("calls").push(Call::Scope(scope));
        Ok(Box::new(SilentProducer))
    }

    fn open_monitor(&self) -> Result<MonitorPlanProducer, String> {
        self.calls.lock().expect("calls").push(Call::Monitor);
        let producer = MultiSourceProducer::start_with(
            &self.plan,
            Box::new(RecordingFactory {
                opened: self.opens.clone(),
            }),
            BlockClock::new(0, 48_000),
            0,
        )
        .expect("the fake plan opens");
        Ok(MonitorPlanProducer {
            producer: Box::new(producer),
            plan: self.plan.clone(),
        })
    }
}

#[test]
fn the_monitor_plan_keeps_game_and_music_and_drops_known_mixers() {
    let tree = ProcessTree::new([
        local_node(),
        node(100, 0, Some("game.exe"), Some(100)),
        node(200, 0, Some("music.exe"), Some(200)),
        node(300, 0, Some("fxsound.exe"), Some(300)),
        node(400, 0, Some("voicemeeter_x64.exe"), Some(400)),
        node(500, 0, Some("voicemeeterpro_x64.exe"), Some(500)),
        node(600, 0, Some("voicemeeter8.exe"), Some(600)),
    ]);
    let raws = [
        raw(1, 100, Some("C:\\Games\\game.exe")),
        raw(2, 200, Some("music.exe")),
        raw(3, 300, Some("C:\\Program Files\\FxSound\\FxSound.exe")),
        raw(
            4,
            400,
            Some("C:\\Program Files\\VB\\Voicemeeter\\voicemeeter_x64.exe"),
        ),
        raw(
            5,
            500,
            Some("C:\\Program Files\\VB\\Voicemeeter\\voicemeeterpro_x64.exe"),
        ),
        raw(
            6,
            600,
            Some("C:\\Program Files\\VB\\Voicemeeter\\voicemeeter8.exe"),
        ),
    ];
    let snapshot = snapshot_of(&raws, tree);

    let resolved = resolve_plan(&snapshot, 999, Some("voxhold-native-rust.exe"))
        .expect("a known mixer copy is a supported configuration");
    assert_eq!(resolved.plan.roots, vec![100, 200]);
    assert_eq!(resolved.plan.excluded_roots, vec![300, 400, 500, 600]);
    assert_eq!(resolved.plan.blocking_notices().count(), 0);
    assert_eq!(
        resolved
            .sessions
            .iter()
            .map(|session| session.pid)
            .collect::<Vec<_>>(),
        vec![100, 200]
    );

    let opened = Arc::new(Mutex::new(Vec::new()));
    let mut producer = start_plan(
        &resolved,
        Box::new(RecordingFactory {
            opened: opened.clone(),
        }),
    )
    .expect("the planned roots open");
    assert_eq!(
        *opened.lock().expect("open log"),
        vec![100, 200],
        "the mixer roots must never be opened"
    );
    assert_eq!(producer.roots().collect::<Vec<_>>(), vec![100, 200]);
    assert_eq!(
        producer.next_block().expect("one mixer block").len(),
        BLOCK_SAMPLES
    );
}

#[test]
fn a_monitor_route_opens_only_the_plan_and_never_a_scope() {
    let plan = CapturePlan {
        roots: vec![100, 200],
        ..CapturePlan::default()
    };
    let platform = FakePlatform::new(plan);

    let opened = open_request_audio(
        true,
        AudioScope::EverythingExceptSelf,
        &monitor_source(),
        &platform,
    )
    .expect("the monitor plan opens")
    .expect("audio was requested");

    assert_eq!(*platform.calls.lock().expect("calls"), vec![Call::Monitor]);
    assert!(matches!(opened.kind, AudioKind::MonitorPlan(_)));
    assert!(
        opened.label.contains("Исходных приложений")
            || opened.label.contains("исходных приложений"),
        "{}",
        opened.label
    );
    assert!(
        !opened.label.contains("100") && !opened.label.contains("200"),
        "the plan label must not expose PIDs: {}",
        opened.label
    );
    assert!(!opened.label.contains("Всё устройство"));
}

#[test]
fn an_unknown_session_image_fails_the_plan_before_any_capture() {
    let tree = ProcessTree::new([local_node(), node(100, 0, None, Some(100))]);
    let snapshot = snapshot_of(&[raw(1, 100, None)], tree);

    let error = resolve_plan(&snapshot, 999, Some("voxhold-native-rust.exe"))
        .expect_err("an unreadable image is not an original");
    assert!(
        error.contains("Происхождение") || error.contains("имя процесса"),
        "{error}"
    );
    assert!(error.contains("без звука"), "{error}");
}

#[test]
fn a_missing_creation_time_is_unconfirmed_and_never_published() {
    let tree = ProcessTree::new([local_node(), node(100, 0, Some("game.exe"), None)]);
    let snapshot = snapshot_of(&[raw(1, 100, Some("game.exe"))], tree);

    let error = resolve_plan(&snapshot, 999, Some("voxhold-native-rust.exe"))
        .expect_err("PID reuse cannot be ruled out");
    assert!(error.contains("подтвердить процесс"), "{error}");
}

#[test]
fn a_shared_process_is_reported_without_blocking_capture() {
    let tree = ProcessTree::new([local_node(), node(100, 0, Some("browser.exe"), Some(100))]);
    let snapshot = snapshot_of(
        &[
            raw(1, 100, Some("browser.exe")),
            raw(2, 100, Some("browser.exe")),
        ],
        tree,
    );

    let resolved = resolve_plan(&snapshot, 999, Some("voxhold-native-rust.exe"))
        .expect("a multi-session original process is still captured once");
    assert_eq!(resolved.plan.roots, vec![100]);
    assert!(resolved.plan.has_shared_process());
    assert!(!resolved.plan.is_confirmed());
}

#[test]
fn an_empty_initial_snapshot_resolves_for_live_refresh() {
    let tree = ProcessTree::new([local_node()]);
    let snapshot = snapshot_of(&[], tree);

    let resolved = resolve_plan(&snapshot, 999, Some("voxhold-native-rust.exe"))
        .expect("starting a monitor before any app plays audio stays valid");
    assert!(resolved.plan.is_empty());
    assert!(resolved.sessions.is_empty());
}

#[test]
fn voxhold_sessions_and_their_tree_are_not_planned() {
    let tree = ProcessTree::new([
        local_node(),
        node(100, 0, Some("game.exe"), Some(100)),
        node(500, 0, Some("voxhold-native-rust.exe"), Some(500)),
        node(600, 500, Some("helper.exe"), Some(600)),
    ]);
    let raws = [
        raw(1, 100, Some("game.exe")),
        raw(2, 500, Some("voxhold-native-rust.exe")),
        raw(3, 600, Some("voxhold-native-rust.exe")),
    ];
    let snapshot = snapshot_of(&raws, tree);

    let resolved = resolve_plan(&snapshot, 999, Some("voxhold-native-rust.exe"))
        .expect("the ordinary game is safe");
    assert_eq!(resolved.plan.roots, vec![100]);
    assert!(!resolved.plan.roots.contains(&500));
    assert!(!resolved.plan.roots.contains(&600));
}

#[test]
fn a_window_stays_an_include_process_and_a_device_is_explicit_only() {
    let window = route_for_with(AudioScope::WindowApplication, &window_source(), |window| {
        assert_eq!(window, 0x1234);
        Ok(4_242)
    })
    .expect("a window resolves to its process");
    assert_eq!(
        window,
        AudioRoute::Scope(CaptureScope::Process { pid: 4_242 })
    );

    let monitor = route_for_with(AudioScope::EverythingExceptSelf, &monitor_source(), |_| {
        panic!("the monitor must not resolve a window process")
    })
    .expect("the monitor has a plan");
    assert_eq!(monitor, AudioRoute::MonitorPlan);

    let device = route_for_with(AudioScope::Device, &monitor_source(), |_| {
        panic!("the device scope needs no window")
    })
    .expect("the device scope is the explicit compatibility choice");
    assert_eq!(device, AudioRoute::Scope(CaptureScope::Device));

    let platform = FakePlatform::new(CapturePlan::default());
    let opened = open_route(
        AudioRoute::Scope(CaptureScope::Process { pid: 4_242 }),
        &platform,
    )
    .expect("the window process opens as one scope");
    assert_eq!(
        *platform.calls.lock().expect("calls"),
        vec![Call::Scope(CaptureScope::Process { pid: 4_242 })]
    );
    assert_eq!(
        opened.kind,
        AudioKind::Scope(CaptureScope::Process { pid: 4_242 })
    );
    assert!(opened.label.contains("4242"), "{}", opened.label);
}

#[test]
fn window_capture_rejects_mixers_voxhold_and_parent_trees_containing_voxhold() {
    let tree = ProcessTree::new([
        local_node(),
        node(100, 0, Some("game.exe"), Some(10)),
        node(200, 0, Some("voicemeeterx64.exe"), Some(20)),
        node(300, 0, Some("chrome.exe"), Some(30)),
        node(301, 300, Some("VoxHold.exe"), Some(31)),
    ]);

    assert!(
        validate_window_capture_pid(100, &tree, 999, Some("VoxHold.exe")).is_ok(),
        "isolated game window must be permitted"
    );
    assert!(
        validate_window_capture_pid(999, &tree, 999, Some("VoxHold.exe")).is_err(),
        "VoxHold own window must be rejected"
    );
    assert!(
        validate_window_capture_pid(200, &tree, 999, Some("VoxHold.exe")).is_err(),
        "virtual mixer window must be rejected"
    );
    assert!(
        validate_window_capture_pid(300, &tree, 999, Some("VoxHold.exe")).is_err(),
        "browser parent process containing VoxHold in its subtree must be rejected"
    );
}

#[test]
fn window_capture_fails_closed_when_target_or_local_pid_missing_from_tree() {
    let tree_missing_target = ProcessTree::new([local_node()]);
    assert!(
        validate_window_capture_pid(100, &tree_missing_target, 999, Some("VoxHold.exe")).is_err(),
        "missing target pid in ProcessTree must fail closed"
    );

    let tree_missing_local = ProcessTree::new([node(100, 0, Some("game.exe"), Some(10))]);
    assert!(
        validate_window_capture_pid(100, &tree_missing_local, 999, Some("VoxHold.exe")).is_err(),
        "missing local VoxHold pid in ProcessTree must fail closed"
    );

    // Malformed parent cycle putting a re-output candidate into Ancestry::Unknown must fail closed.
    let tree_cycle_mixer = ProcessTree::new([
        local_node(),
        node(100, 0, Some("game.exe"), Some(10)),
        node(200, 201, Some("voicemeeterx64.exe"), Some(20)),
        node(201, 200, Some("helper.exe"), Some(20)),
    ]);
    assert!(
        validate_window_capture_pid(100, &tree_cycle_mixer, 999, Some("VoxHold.exe")).is_err(),
        "Ancestry::Unknown for a re-output mixer candidate must fail closed"
    );
}
