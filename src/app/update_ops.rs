//! Background update controller: start-up cleanup, periodic checks, download,
//! cancellation and launching the helper.
//!
//! The UI thread never waits on the network or on the filesystem. A generation
//! discards late answers of a superseded manual check or download. Logging out
//! and closing the panel only hide the surface: neither drops a check, a
//! download or a staged package, so the generation is not bumped by them.

use super::update_install::acquire_install_lock;
use super::update_progress::ProgressCounters;
use super::*;
use crate::update::{self, UpdatePhase, UpdatePrefs};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;
use voxhold_update::download::CancelToken;
use voxhold_update::manifest::VerifiedManifest;
use voxhold_update::stage::{updates_root_for, StagedUpdate};
use voxhold_update::verify::UpdatePublicKey;

mod background;

const START_DELAY: Duration = Duration::from_secs(3);
/// Startup budget for finding and verifying a ready package. A faster scan
/// returns immediately via oneshot (0 ms extra delay); a slower scan transitions
/// the panel to Ready whenever it completes without blocking the check clock.
const STARTUP_SCAN_BUDGET: Duration = Duration::from_millis(500);
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const SECOND_CLEANUP_DELAY: Duration = Duration::from_secs(10);
pub(super) const HELPER_NAME: &str = "voxhold-updater.exe";
pub(super) const HELPER_READY_NAME: &str = "helper-ready.ok";
pub(super) const HELPER_READY_TIMEOUT: Duration = Duration::from_secs(15);
const PACKAGE_EXE_NAME: &str = "Voxhold.exe";
pub(super) const HANDSHAKE_NAME: &str = "handshake.ok";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// One helper launch request. Paths are absolute.
pub(super) struct LaunchRequest {
    pub exe: PathBuf,
    pub args: Vec<OsString>,
}

#[cfg(test)]
impl LaunchRequest {
    pub fn has_arg(&self, value: &str) -> bool {
        self.args.iter().any(|arg| arg == value)
    }

    pub fn value_after(&self, flag: &str) -> Option<String> {
        self.args
            .iter()
            .position(|arg| arg == flag)
            .and_then(|index| self.args.get(index + 1))
            .map(|value| value.to_string_lossy().into_owned())
    }
}

/// Seam used by the tests to observe the helper command line.
pub(super) trait UpdateLauncher {
    fn launch(&self, request: &LaunchRequest) -> Result<(), String>;
}

/// Production launcher: a windowless helper that waits for this PID.
pub(super) struct ProcessUpdateLauncher;

impl UpdateLauncher for ProcessUpdateLauncher {
    fn launch(&self, request: &LaunchRequest) -> Result<(), String> {
        let mut command = std::process::Command::new(&request.exe);
        command.args(&request.args);
        command.stdin(std::process::Stdio::null());
        command.stdout(std::process::Stdio::null());
        command.stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command
            .spawn()
            .map(|_| ())
            .map_err(|_| "Не удалось запустить установщик.".to_string())
    }
}

/// Controller state owned by `Voxhold`.
pub(super) struct UpdateUi {
    pub phase: UpdatePhase,
    pub verified: Option<VerifiedManifest>,
    pub declined: Option<semver::Version>,
    pub prefs: UpdatePrefs,
    pub generation: u64,
    pub cancel: Option<CancelToken>,
    pub cancelling: bool,
    pub auto_started: update::VersionSet,
    pub auto_suppressed: update::VersionSet,
    pub panel_open: bool,
    pub hover: bool,
    pub prefs_error: Option<String>,
    pub prefs_path: Option<PathBuf>,
    pub refusal_path: Option<PathBuf>,
    pub single_instance: bool,
    #[cfg(windows)]
    pub install_lock: Option<isize>,
    pub install_dir: PathBuf,
    pub exe_name: String,
    pub root_override: Option<PathBuf>,
    pub proof_key: Option<UpdatePublicKey>,
    pub launcher: Box<dyn UpdateLauncher>,
    pub quit_requested: bool,
    pub download_starts: u32,
    pub download_task_enabled: bool,
    pub wait_for_helper_ready: bool,
    pub confirm_install: bool,
    pub helper_pending: bool,
    pub clock_task: Option<gpui::Task<()>>,
    pub work_task: Option<gpui::Task<()>>,
    pub cleanup_task: Option<gpui::Task<()>>,
    pub progress_task: Option<gpui::Task<()>>,
    pub retry_task: Option<gpui::Task<()>>,
    pub late_scan_task: Option<gpui::Task<()>>,
    pub progress: Option<Arc<ProgressCounters>>,
    pub throttle_bps: Option<Arc<AtomicU64>>,
    pub ready: Option<StagedUpdate>,
    pub root: Option<PathBuf>,
    pub handshake_error: Option<String>,
    pub release_notes: Option<update::ReleaseNotesSnapshot>,
    pub installed_notes: Option<update::ReleaseNotesSnapshot>,
    pub installed_notes_open: bool,
    pub check_retry_count: u8,
    pub last_check_background: bool,
    pub check_in_flight: bool,
    pub startup_check_pending: bool,
}

impl UpdateUi {
    pub fn new() -> Self {
        let exe = std::env::current_exe().ok();
        let install_dir = exe
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let exe_name = exe
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Voxhold.exe".into());
        let prefs_path = update::prefs_path();
        let prefs = update::load_prefs(prefs_path.as_deref());
        let declined = prefs.declined();
        Self {
            phase: UpdatePhase::Idle,
            verified: None,
            declined,
            prefs,
            generation: 0,
            cancel: None,
            cancelling: false,
            auto_started: update::VersionSet::new(),
            auto_suppressed: update::VersionSet::new(),
            panel_open: false,
            hover: false,
            prefs_error: None,
            refusal_path: Some(update::refusal_path(prefs_path.as_deref(), &install_dir)),
            single_instance: true,
            #[cfg(windows)]
            install_lock: None,
            prefs_path,
            install_dir,
            exe_name,
            root_override: None,
            proof_key: None,
            launcher: Box::new(ProcessUpdateLauncher),
            quit_requested: false,
            download_starts: 0,
            download_task_enabled: true,
            wait_for_helper_ready: !cfg!(test),
            confirm_install: false,
            helper_pending: false,
            clock_task: None,
            work_task: None,
            cleanup_task: None,
            progress_task: None,
            retry_task: None,
            late_scan_task: None,
            progress: None,
            throttle_bps: None,
            ready: None,
            root: None,
            handshake_error: None,
            release_notes: None,
            installed_notes: None,
            installed_notes_open: false,
            check_retry_count: 0,
            last_check_background: false,
            check_in_flight: false,
            startup_check_pending: false,
        }
    }
}

impl Voxhold {
    /// Start the startup cleanup and the 3 s / 6 h check clock.
    pub(crate) fn start_update(
        &mut self,
        after_update: bool,
        handshake_written: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let install = self.update.install_dir.clone();
        #[cfg(windows)]
        if self.update.install_lock.is_none() {
            match acquire_install_lock(&install) {
                Some(handle) => self.update.install_lock = Some(handle),
                None => self.update.single_instance = false,
            }
        }
        let single_instance = self.update.single_instance;
        if single_instance {
            self.merge_install_refusal();
        }
        let root_override = self
            .update
            .root_override
            .clone()
            .or_else(|| updates_root_for(&install).ok());
        let current = update::current_version();
        let (recovery_allowed, cleanup_staging) = startup_scan_flags(
            single_instance,
            startup_recovery_allowed(after_update, handshake_written),
        );
        let executor = cx.background_executor().clone();
        let runtime = self.runtime.clone();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<(
            update::StartupScan,
            Option<update::ReleaseNotesSnapshot>,
        )>();
        std::thread::spawn(move || {
            let scan = update::startup_scan(
                &install,
                &current,
                root_override.as_deref(),
                recovery_allowed,
                cleanup_staging,
            );
            let installed_notes = scan
                .root
                .as_deref()
                .and_then(|root| update::load_installed_notes(root, &current));
            let _ = tx.send((scan, installed_notes));
        });

        self.update.clock_task = Some(cx.spawn_in(window, async move |this, window| {
            enum ScanWait {
                Done((update::StartupScan, Option<update::ReleaseNotesSnapshot>)),
                TimedOut(
                    tokio::sync::oneshot::Receiver<(
                        update::StartupScan,
                        Option<update::ReleaseNotesSnapshot>,
                    )>,
                ),
                Closed,
            }

            let wait = runtime
                .spawn(async move {
                    match tokio::time::timeout(STARTUP_SCAN_BUDGET, &mut rx).await {
                        Ok(Ok(payload)) => ScanWait::Done(payload),
                        Ok(Err(_)) => ScanWait::Closed,
                        Err(_) => ScanWait::TimedOut(rx),
                    }
                })
                .await
                .unwrap_or(ScanWait::Closed);

            let mut auto = false;
            match wait {
                ScanWait::Done((scan, installed_notes)) => {
                    auto = this
                        .update_in(window, |view, window, cx| {
                            view.update.installed_notes = installed_notes;
                            let auto = view.apply_startup_scan_auto(scan, true, cx);
                            if auto {
                                view.install_ready_confirmed(window, cx, true);
                            }
                            auto && view.install_started()
                        })
                        .unwrap_or(false);
                }
                ScanWait::TimedOut(late_rx) => {
                    // Continue immediately to the 3 s check clock while letting the slow
                    // disk scan finish without an artificial 5.5 s drop cliff.
                    let late_runtime = runtime.clone();
                    let _ = this.update_in(window, |view, window, cx| {
                        view.update.late_scan_task =
                            Some(cx.spawn_in(window, async move |this, window| {
                                let Ok(Ok((scan, installed_notes))) =
                                    late_runtime.spawn(late_rx).await
                                else {
                                    return;
                                };
                                let _ = this.update_in(window, |view, _, cx| {
                                    view.update.installed_notes = installed_notes;
                                    view.apply_startup_scan_auto(scan, false, cx);
                                });
                            }));
                    });
                }
                ScanWait::Closed => {}
            }
            if auto {
                return;
            }
            let _ = this.update_in(window, |view, _, _| {
                view.update.startup_check_pending = true;
            });
            executor.timer(START_DELAY).await;
            let _ = this.update_in(window, |view, _, cx| {
                view.update.startup_check_pending = false;
                view.check_updates_background(cx);
            });
            loop {
                executor.timer(CHECK_INTERVAL).await;
                let _ = this.update_in(window, |view, _, cx| {
                    view.update.check_retry_count = 0;
                    view.update.retry_task = None;
                    view.check_updates_background(cx);
                });
            }
        }));

        let executor = cx.background_executor().clone();
        let cleanup_executor = cx.background_executor().clone();
        self.update.cleanup_task = Some(cx.spawn(async move |this, cx| {
            executor.timer(SECOND_CLEANUP_DELAY).await;
            let Ok((root, ready, active, single_instance)) = this.update(cx, |view, _| {
                let active = match &view.update.phase {
                    UpdatePhase::Downloading { version, .. }
                    | UpdatePhase::Preparing { version } => Some(version.clone()),
                    _ => None,
                };
                (
                    view.update.root.clone(),
                    view.update
                        .ready
                        .as_ref()
                        .map(|staged| staged.version.to_string()),
                    active,
                    view.update.single_instance,
                )
            }) else {
                return;
            };
            if !single_instance {
                return;
            }
            let Some(root) = root else {
                return;
            };
            let mut keep: Vec<String> = Vec::new();
            if let Some(ready) = ready {
                keep.push(ready);
            }
            if let Some(active) = active {
                keep.push(active);
            }
            let _ = cleanup_executor
                .spawn(async move {
                    let keep_refs: Vec<&str> = keep.iter().map(String::as_str).collect();
                    update::second_cleanup_keeping(&root, &keep_refs)
                })
                .await;
        }));
    }

    #[cfg(test)]
    pub(super) fn apply_startup_scan(&mut self, scan: update::StartupScan, cx: &mut Context<Self>) {
        self.apply_startup_scan_auto(scan, false, cx);
    }

    /// Apply the startup scan and optionally decide that this launch installs.
    pub(super) fn apply_startup_scan_auto(
        &mut self,
        scan: update::StartupScan,
        allow_auto: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(root) = scan.root {
            self.update.root = Some(root);
        }
        if let Some(error) = scan.error {
            eprintln!("voxhold-update: {error}");
        }
        if let Some(warning) = scan.warning {
            eprintln!("voxhold-update: {warning}");
        }
        let Some(staged) = scan.ready else {
            return false;
        };
        if matches!(
            &self.update.phase,
            UpdatePhase::Downloading { .. }
                | UpdatePhase::Preparing { .. }
                | UpdatePhase::Installing
        ) {
            return false;
        }
        if self.update.release_notes.is_none() {
            self.update.release_notes = update::notes_from_staged(&staged);
        }
        self.update.ready = Some(staged.clone());
        self.update.generation = self.update.generation.wrapping_add(1);
        if let Some(cancel) = &self.update.cancel {
            cancel.cancel();
        }
        self.update.cancel = None;
        self.update.check_in_flight = false;
        let auto = allow_auto
            && self.update.single_instance
            && update::should_auto_install(&self.update.prefs, &staged, &update::current_version());
        self.update.phase = UpdatePhase::Ready {
            version: staged.version.to_string(),
            staged,
        };
        cx.notify();
        auto
    }
}

/// Whether two visible phases are indistinguishable for the poller.
pub(super) fn same_visible_phase(left: &UpdatePhase, right: &UpdatePhase) -> bool {
    match (left, right) {
        (
            UpdatePhase::Downloading {
                version: left_version,
                downloaded: left_downloaded,
                total: left_total,
            },
            UpdatePhase::Downloading {
                version: right_version,
                downloaded: right_downloaded,
                total: right_total,
            },
        ) => {
            left_version == right_version
                && left_downloaded == right_downloaded
                && left_total == right_total
        }
        (UpdatePhase::Preparing { version: left }, UpdatePhase::Preparing { version: right }) => {
            left == right
        }
        _ => false,
    }
}

pub(super) fn startup_recovery_allowed(after_update: bool, handshake_written: bool) -> bool {
    !after_update || handshake_written
}

pub(super) fn startup_scan_flags(single_instance: bool, recovery_allowed: bool) -> (bool, bool) {
    (recovery_allowed && single_instance, single_instance)
}

pub(super) fn packaged_exe_name(app_dir: &Path, running: &str) -> Option<String> {
    if !running.is_empty() && app_dir.join(running).is_file() {
        return Some(running.to_string());
    }
    if running != PACKAGE_EXE_NAME && app_dir.join(PACKAGE_EXE_NAME).is_file() {
        return Some(PACKAGE_EXE_NAME.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::update_progress::phase_counter;
    use super::*;
    use voxhold_update::stage::StagePhase;

    #[test]
    fn the_process_checks_after_three_seconds_and_then_every_six_hours() {
        assert_eq!(START_DELAY, Duration::from_secs(3));
        assert_eq!(CHECK_INTERVAL, Duration::from_secs(6 * 60 * 60));
    }

    #[test]
    fn the_phase_callback_restarts_and_reaches_preparing() {
        let progress = Arc::new(ProgressCounters::new(771));
        let report = phase_counter(progress.clone());
        progress.set(512, Some(771));
        report(StagePhase::Preparing);
        assert_eq!(progress.phase(), StagePhase::Preparing);
        assert_eq!(progress.snapshot(), (512, 771));
        report(StagePhase::Downloading { total: 4_000 });
        assert_eq!(progress.phase(), StagePhase::Downloading { total: 4_000 });
        assert_eq!(progress.snapshot(), (0, 4_000));
    }
}
