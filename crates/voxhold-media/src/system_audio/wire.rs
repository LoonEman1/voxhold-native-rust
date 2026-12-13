//! Publication wiring for the monitor capture plan.
//!
//! The explicit window choice stays a process-loopback INCLUDE and the
//! explicit "all output device" choice stays a device loopback. The monitor
//! choice never uses the legacy exclude-self scope: it resolves a
//! [`CapturePlan`](super::plan::CapturePlan) from the current sessions and
//! starts one [`MultiSourceProducer`](super::mix::MultiSourceProducer). A
//! failed, empty or unconfirmed plan is an error, never a silent whole-device
//! fallback.
//!
//! A monitor attempt resolves the plan when it starts, then keeps it live: the
//! bounded [`super::refresh`] worker re-enumerates sessions and applies a root
//! diff to the one mixer without blocking the UI or audio thread. Window and
//! device scopes stay single captures, and a restart still re-enumerates.

use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    AudioProducer, AudioScope, CaptureScope, SystemAudio,
    enumerator::CaptureSnapshot,
    mix::{CaptureSourceFactory, MultiSourceProducer},
    plan::{CapturePlan, PlanNotice, plan_monitor_capture},
};
#[cfg(windows)]
use super::{
    enumerator::{SessionSource, SystemSessionSource},
    mix::ProcessLoopbackFactory,
};
use crate::screen_capture::ScreenSource;

/// What the publication path decided to open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AudioRoute {
    /// One existing endpoint/process loopback. The window path resolves to
    /// `Process { pid }`; `Device` is accepted only as the explicit
    /// compatibility choice.
    Scope(CaptureScope),
    /// Capture the original sessions of the monitor plan and mix them.
    MonitorPlan,
}

/// The route and opened producer of one attempt.
pub(crate) struct OpenedAudio {
    pub producer: Box<dyn AudioProducer>,
    /// Honest local label for the on-air card. It never becomes a wire field.
    pub label: String,
    /// Which route opened the producer. Production only needs the producer and
    /// label; the exact type is asserted by the route tests.
    #[cfg_attr(not(test), allow(dead_code))]
    pub kind: AudioKind,
}

/// Which route produced [`OpenedAudio`]. Tests use it to prove that a monitor
/// attempt opened a mixer, not a whole-device or exclude-self scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AudioKind {
    Scope(CaptureScope),
    MonitorPlan(CapturePlan),
}

/// The capture primitives the publication path needs. The production
/// implementation opens WASAPI; tests substitute fakes without a device.
pub(crate) trait AudioPlatform {
    fn open_scope(&self, scope: CaptureScope) -> Result<Box<dyn AudioProducer>, String>;
    fn open_monitor(&self) -> Result<MonitorPlanProducer, String>;

    /// Validate that the monitor route and OS process-loopback capability can
    /// open before stopping a live publication, without spawning the refresh
    /// worker.
    fn preflight_monitor(&self, _cancelled: &AtomicBool) -> Result<String, String> {
        self.open_monitor().map(|opened| plan_label(&opened.plan))
    }
}

/// An opened monitor mix together with the plan that produced it. Production
/// wraps the mixer in [`RefreshProducer`](super::refresh::RefreshProducer); the
/// fakes used by the route tests can hand the bare mixer.
pub(crate) struct MonitorPlanProducer {
    pub producer: Box<dyn AudioProducer>,
    pub plan: CapturePlan,
}

/// The real platform. Every open is bounded inside [`SystemAudio`] or the
/// mixer factory; callers still keep this off the UI and audio threads.
pub(crate) struct SystemPlatform;

impl AudioPlatform for SystemPlatform {
    fn open_scope(&self, scope: CaptureScope) -> Result<Box<dyn AudioProducer>, String> {
        #[cfg(windows)]
        if let CaptureScope::Process { pid } = scope {
            let tree = super::enumerator::fresh_process_tree()?;
            let local_image = super::enumerator::local_image_name();
            validate_window_capture_pid(pid, &tree, std::process::id(), local_image.as_deref())?;
        }
        SystemAudio::start(scope).map(|capture| Box::new(capture) as Box<dyn AudioProducer>)
    }

    fn open_monitor(&self) -> Result<MonitorPlanProducer, String> {
        open_monitor_plan()
    }

    fn preflight_monitor(&self, cancelled: &AtomicBool) -> Result<String, String> {
        preflight_monitor_plan(cancelled)
    }
}

/// Reject window process-loopback targets that belong to Voxhold, to a known
/// virtual mixer re-output, or whose process subtree contains Voxhold/mixer
/// (for example a browser/launcher that started Voxhold).
pub(crate) fn validate_window_capture_pid(
    pid: u32,
    tree: &super::process_tree::ProcessTree,
    local_pid: u32,
    local_image: Option<&str>,
) -> Result<(), String> {
    use super::process_tree::{Ancestry, image_name};

    if pid == 0 {
        return Err("Процесс выбранного окна не определён.".into());
    }
    if tree.node(pid).is_none() {
        return Err("Процесс выбранного окна отсутствует в снимке процессов.".into());
    }
    if local_pid != 0 && tree.node(local_pid).is_none() {
        return Err("Процесс Voxhold отсутствует в снимке процессов.".into());
    }
    let local_image = local_image.map(image_name).filter(|name| !name.is_empty());
    let is_voxhold_pid = |candidate: u32| {
        (local_pid != 0 && candidate == local_pid)
            || local_image.is_some_and(|local| {
                tree.image_name(candidate)
                    .is_some_and(|img| img.eq_ignore_ascii_case(local))
            })
    };
    let is_reoutput_pid = |candidate: u32| {
        tree.image_name(candidate)
            .is_some_and(super::enumerator::is_known_reoutput_image)
    };

    if is_voxhold_pid(pid) {
        return Err(
            "Выбранное окно принадлежит Voxhold; захват его звука приведёт к эху собеседников."
                .into(),
        );
    }
    if is_reoutput_pid(pid) {
        return Err(
            "Выбранное окно принадлежит виртуальному аудиомикшеру; захват его звука продублирует голоса собеседников."
                .into(),
        );
    }
    for candidate in tree.pids() {
        if candidate == pid {
            continue;
        }
        if (is_voxhold_pid(candidate) || is_reoutput_pid(candidate))
            && matches!(
                tree.subtree_relation(pid, candidate),
                Ancestry::Descendant | Ancestry::Unknown
            )
        {
            return Err(
                "Дерево процессов выбранного окна включает Voxhold или виртуальный микшер; захват звука отклонён для защиты от эха."
                    .into(),
            );
        }
    }
    if local_pid != 0 && tree.subtree_relation(pid, local_pid) == Ancestry::Unknown {
        return Err(
            "Не удалось подтвердить изоляцию дерева процессов выбранного окна от Voxhold.".into(),
        );
    }
    Ok(())
}

/// A plan resolved from one snapshot. Root sessions are kept for the factory's
/// identity check; they stay in memory only and never enter a wire contract.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedPlan {
    pub plan: CapturePlan,
    pub sessions: Vec<super::plan::AudioSessionSnapshot>,
}

/// Resolve the monitor plan and require it to be publishable.
///
/// An empty initial snapshot with no blocking notices (e.g. 0 active apps yet)
/// is valid: the mixer starts silent and [`super::refresh::MonitorRefresh`]
/// adds applications as they start playing. A rejected re-output, a
/// multi-session original app (`SharedProcess`), or an excluded elevated
/// process alongside confirmed roots does not block publication.
pub(crate) fn resolve_plan(
    snapshot: &CaptureSnapshot,
    local_pid: u32,
    local_image: Option<&str>,
) -> Result<ResolvedPlan, String> {
    let plan = plan_monitor_capture(&snapshot.sessions, &snapshot.tree, local_pid, local_image);
    if let Some(notice) = plan.blocking_notices().next() {
        return Err(notice_error(notice));
    }
    if plan.is_empty() && plan.has_missing_creation_time() {
        return Err(empty_plan_error(&plan));
    }
    let mut sessions = Vec::with_capacity(plan.roots.len());
    for root in &plan.roots {
        let session = snapshot
            .sessions
            .iter()
            .find(|session| {
                session.pid == *root
                    && session.state == super::plan::SessionState::Active
                    && !session.is_system_sounds
                    && session.role != super::plan::SessionRole::Reoutput
            })
            .cloned()
            .ok_or_else(|| {
                format!("Не найдена подтверждённая звуковая сессия процесса PID {root}.")
            })?;
        sessions.push(session);
    }
    Ok(ResolvedPlan { plan, sessions })
}

fn empty_plan_error(plan: &CapturePlan) -> String {
    if let Some(notice) = plan.blocking_notices().next() {
        return notice_error(notice);
    }
    if let Some(notice) = plan
        .notices
        .iter()
        .copied()
        .find(|notice| matches!(notice, PlanNotice::MissingCreationTime { .. }))
    {
        return notice_error(notice);
    }
    "Не найдено исходных звуковых сессий для показа монитора. Показ без звука.".into()
}

fn notice_error(notice: PlanNotice) -> String {
    let reason = match notice {
        PlanNotice::NoPlannedAudio => {
            "Не найдено исходных звуковых сессий для показа монитора.".to_owned()
        }
        PlanNotice::SharedProcess { pid } => format!(
            "Несколько звуковых сессий использует один процесс PID {pid}; Windows не разделяет его на отдельные источники."
        ),
        PlanNotice::SharedExcludedAudio { pid } => format!(
            "В захватываемом процессе PID {pid} есть исключённый звук; смешивать его нельзя."
        ),
        PlanNotice::UnverifiedOrigin { pid } => {
            format!("Происхождение звука процесса PID {pid} не подтверждено.")
        }
        PlanNotice::UnsafeSubtree { pid } => format!(
            "Звук процесса PID {pid} пересекается с Voxhold или подтверждённым повторным выводом микшера."
        ),
        PlanNotice::UnknownAncestry { pid } => {
            format!("Не удалось определить дерево процессов PID {pid}.")
        }
        PlanNotice::LocalProcessMissing => {
            "Процесс Voxhold отсутствует в снимке процессов.".to_owned()
        }
        PlanNotice::LocalImageUnknown => "Не удалось определить образ процесса Voxhold.".to_owned(),
        PlanNotice::MissingImageName { pid } => {
            format!("Не удалось прочитать имя процесса PID {pid}.")
        }
        PlanNotice::MissingCreationTime { pid } => {
            format!("Не удалось подтвердить процесс PID {pid} до начала захвата.")
        }
        // A rejected re-output is deliberately not blocking; this arm exists
        // only so every notice stays exhaustive.
        PlanNotice::ExcludedReoutput { .. } => return String::new(),
    };
    format!("{reason} Показ без звука.")
}

/// Resolve the requested user scope to the route that is really opened.
///
/// This is the fallible monitor entry point that keeps
/// [`AudioScope::resolve`] and its compatibility tests intact. A window still
/// resolves to an INCLUDE process scope; only the monitor choice becomes a
/// plan, and only an explicit device choice opens the whole endpoint.
pub(crate) fn route_for_with(
    scope: AudioScope,
    source: &ScreenSource,
    window_process_id: impl FnOnce(u64) -> Result<u32, String>,
) -> Result<AudioRoute, String> {
    match scope {
        AudioScope::EverythingExceptSelf => Ok(AudioRoute::MonitorPlan),
        other => other
            .resolve_with(source, window_process_id)
            .map(AudioRoute::Scope),
    }
}

fn route_for(scope: AudioScope, source: &ScreenSource) -> Result<AudioRoute, String> {
    route_for_with(scope, source, super::platform::window_process_id)
}

/// Validate the audio route during a live quality-change preflight without
/// starting a background monitor-refresh worker.
pub(crate) fn preflight_request_audio(
    audio: bool,
    scope: AudioScope,
    source: &ScreenSource,
    cancelled: &AtomicBool,
    platform: &dyn AudioPlatform,
) -> Result<Option<String>, String> {
    if !audio {
        return Ok(None);
    }
    if cancelled.load(Ordering::SeqCst) {
        return Err(crate::publisher::preflight::PREFLIGHT_CANCELLED.into());
    }
    let route =
        route_for(scope, source).map_err(|error| format!("Системный звук недоступен: {error}"))?;
    match route {
        AudioRoute::Scope(scope) => {
            let producer = platform
                .open_scope(scope)
                .map_err(|error| format!("Системный звук недоступен: {error}"))?;
            drop(producer);
            Ok(Some(scope.describe()))
        }
        AudioRoute::MonitorPlan => platform
            .preflight_monitor(cancelled)
            .map(Some)
            .map_err(|error| format!("Системный звук недоступен: {error}")),
    }
}

/// Open the audio route of one request. Returns `None` when the user did not
/// ask for system audio. A monitor failure is returned before any whole-device
/// capture can be opened.
pub(crate) fn open_request_audio(
    audio: bool,
    scope: AudioScope,
    source: &ScreenSource,
    platform: &dyn AudioPlatform,
) -> Result<Option<OpenedAudio>, String> {
    if !audio {
        return Ok(None);
    }
    let route =
        route_for(scope, source).map_err(|error| format!("Системный звук недоступен: {error}"))?;
    open_route(route, platform).map(Some)
}

/// Open one already chosen route. Kept separate from [`open_request_audio`] so
/// tests can drive a route without a desktop.
pub(crate) fn open_route(
    route: AudioRoute,
    platform: &dyn AudioPlatform,
) -> Result<OpenedAudio, String> {
    match route {
        AudioRoute::Scope(scope) => {
            let producer = platform
                .open_scope(scope)
                .map_err(|error| format!("Системный звук недоступен: {error}"))?;
            Ok(OpenedAudio {
                producer,
                label: scope.describe(),
                kind: AudioKind::Scope(scope),
            })
        }
        AudioRoute::MonitorPlan => {
            let opened = platform
                .open_monitor()
                .map_err(|error| format!("Системный звук недоступен: {error}"))?;
            let label = plan_label(&opened.plan);
            Ok(OpenedAudio {
                producer: opened.producer,
                label,
                kind: AudioKind::MonitorPlan(opened.plan),
            })
        }
    }
}

/// Local label of a confirmed plan. It lists only a source count, never PIDs or
/// image paths.
fn plan_label(plan: &CapturePlan) -> String {
    let mut label = format!(
        "Звук исходных приложений (источников: {})",
        plan.roots.len()
    );
    if plan.excluded_reoutput().next().is_some() {
        label.push_str("; повторный вывод микшера исключён");
    }
    label
}

#[cfg(windows)]
fn preflight_monitor_plan(cancelled: &AtomicBool) -> Result<String, String> {
    let source = SystemSessionSource;
    let snapshot = source.capture_snapshot()?;
    if cancelled.load(Ordering::SeqCst) {
        return Err(crate::publisher::preflight::PREFLIGHT_CANCELLED.into());
    }
    let local_image = super::enumerator::local_image_name();
    let local_pid = std::process::id();
    let resolved = resolve_plan(&snapshot, local_pid, local_image.as_deref())?;
    if cancelled.load(Ordering::SeqCst) {
        return Err(crate::publisher::preflight::PREFLIGHT_CANCELLED.into());
    }
    let probe_scope = resolved
        .sessions
        .first()
        .map(|session| CaptureScope::Process { pid: session.pid })
        .unwrap_or(CaptureScope::Process { pid: local_pid });
    let probe = SystemAudio::start(probe_scope)?;
    drop(probe);
    Ok(plan_label(&resolved.plan))
}

#[cfg(not(windows))]
fn preflight_monitor_plan(_cancelled: &AtomicBool) -> Result<String, String> {
    Err("Раздельный захват исходного звука доступен только в Windows.".into())
}

/// Production monitor path: enumerate now, resolve now, open now.
#[cfg(windows)]
fn open_monitor_plan() -> Result<MonitorPlanProducer, String> {
    let source = SystemSessionSource;
    let snapshot = source.capture_snapshot()?;
    let local_image = super::enumerator::local_image_name();
    let local_pid = std::process::id();
    let resolved = resolve_plan(&snapshot, local_pid, local_image.as_deref())?;

    let mut factory = ProcessLoopbackFactory::new()
        .with_process_tree_provider(super::enumerator::fresh_process_tree);
    for session in &resolved.sessions {
        factory.expect(session.clone());
    }
    let producer = start_plan(&resolved, Box::new(factory))?;
    let active = resolved
        .sessions
        .iter()
        .map(|session| (session.pid, session.creation_time))
        .collect();
    let (refresh, commands) = super::refresh::MonitorRefresh::spawn(
        Box::new(source),
        local_pid,
        local_image,
        producer.opener(),
        active,
        super::refresh::REFRESH_INTERVAL,
    );
    let producer = super::refresh::RefreshProducer::new(producer, refresh, commands);
    Ok(MonitorPlanProducer {
        producer: Box::new(producer),
        plan: resolved.plan,
    })
}

#[cfg(not(windows))]
fn open_monitor_plan() -> Result<MonitorPlanProducer, String> {
    Err("Раздельный захват исходного звука доступен только в Windows.".into())
}

/// Start the mixer of an already resolved plan. This is strict: one failed
/// root fails the whole start and no other route is substituted.
pub(crate) fn start_plan(
    resolved: &ResolvedPlan,
    factory: Box<dyn CaptureSourceFactory>,
) -> Result<MultiSourceProducer, String> {
    MultiSourceProducer::start(&resolved.plan, factory)
        .map_err(|error| format!("Не удалось открыть исходный звук: {error}"))
}

#[cfg(test)]
mod tests;
