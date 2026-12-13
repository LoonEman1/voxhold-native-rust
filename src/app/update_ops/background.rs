//! Background check retries, download lifecycle, throttling, and preference handlers.

use super::*;
use crate::update::{self, RetryKind, UpdatePhase, UpdatePrefs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use voxhold_update::check::{check_signed_manifest, CheckRequest};
use voxhold_update::download::{CancelToken, CALL_THROTTLE_BPS};
use voxhold_update::error::UpdateError;
use voxhold_update::manifest::{VerifiedManifest, WindowsVersion};
use voxhold_update::package::read_package_json_from_dir;
use voxhold_update::stage::{
    installation_id, stage_update, updates_root, StageMethod, StageOutcome, StagePhase,
    StageRequest,
};
use voxhold_update::verify::embedded_public_key;

const PROGRESS_TICK: Duration = Duration::from_millis(100);
const BACKGROUND_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

impl Voxhold {
    /// Manual check triggered by the UI button. Resets background retry state.
    pub(in crate::app) fn check_updates(&mut self, cx: &mut Context<Self>) {
        self.update.check_retry_count = 0;
        self.update.retry_task = None;
        self.run_check_updates(false, cx);
    }

    /// Background check triggered by the startup timer, 6 h clock, retry timer,
    /// or network-online hook.
    pub(in crate::app) fn check_updates_background(&mut self, cx: &mut Context<Self>) {
        self.run_check_updates(true, cx);
    }

    /// Hook called when the network or account WebSocket reconnects after offline.
    #[allow(dead_code)]
    pub(crate) fn notify_network_online(&mut self, cx: &mut Context<Self>) {
        self.update.check_retry_count = 0;
        self.update.retry_task = None;
        match &self.update.phase {
            UpdatePhase::Error {
                retry: RetryKind::Download,
                ..
            } if self.update.verified.is_some()
                && self.update.prefs.auto_download
                && self.update.single_instance =>
            {
                self.start_download(cx);
            }
            UpdatePhase::Idle => {
                if !self.update.startup_check_pending {
                    self.check_updates_background(cx);
                }
            }
            UpdatePhase::Error {
                retry: RetryKind::Check,
                ..
            } => {
                self.check_updates_background(cx);
            }
            _ => {}
        }
    }

    /// Fetch and verify the signed manifest, one check at a time.
    ///
    /// Periodic checks also run while `UpdatePhase::Ready` so a newly published
    /// newer version supersedes an older staged update seamlessly.
    fn run_check_updates(&mut self, background: bool, cx: &mut Context<Self>) {
        if matches!(
            &self.update.phase,
            UpdatePhase::Checking
                | UpdatePhase::Downloading { .. }
                | UpdatePhase::Preparing { .. }
                | UpdatePhase::Installing
        ) {
            return;
        }
        if matches!(
            &self.update.phase,
            UpdatePhase::Error {
                retry: RetryKind::Install,
                ..
            }
        ) {
            return;
        }
        if self.update.check_in_flight {
            return;
        }
        self.update.startup_check_pending = false;
        let (manifest_url, signature_url) = match update::update_urls() {
            Ok(urls) => urls,
            Err(error) => {
                self.fail_check(error, cx);
                return;
            }
        };
        let key = match embedded_public_key() {
            Ok(key) => key,
            Err(error) => {
                self.fail_check(error, cx);
                return;
            }
        };
        self.update.last_check_background = background;
        self.update.generation = self.update.generation.wrapping_add(1);
        let generation = self.update.generation;
        let cancel = CancelToken::new();
        self.update.cancel = Some(cancel.clone());
        self.update.cancelling = false;
        self.update.check_in_flight = true;
        // If a staged update is already Ready, keep it visible instead of replacing
        // the panel with `Checking` during a periodic check.
        if self.update.ready.is_none() {
            self.update.phase = UpdatePhase::Checking;
        }
        cx.notify();
        let runtime = self.runtime.clone();
        self.update.work_task = Some(cx.spawn(async move |this, cx| {
            let result = runtime
                .spawn(async move {
                    check_signed_manifest(CheckRequest {
                        manifest_url: &manifest_url,
                        signature_url: &signature_url,
                        key: &key,
                        cancel,
                    })
                    .await
                })
                .await
                .unwrap_or_else(|_| Err(UpdateError::Network("update task failed".into())));
            let _ = this.update(cx, |view, cx| view.finish_check(generation, result, cx));
        }));
    }

    fn fail_check(&mut self, error: UpdateError, cx: &mut Context<Self>) {
        self.update.cancel = None;
        self.update.check_in_flight = false;
        if let Some(staged) = self.update.ready.clone() {
            self.update.phase = UpdatePhase::Ready {
                version: staged.version.to_string(),
                staged,
            };
        } else {
            self.update.phase = UpdatePhase::Error {
                message: update::message_for_error(&error),
                retry: RetryKind::Check,
            };
        }
        cx.notify();
    }

    pub(in crate::app) fn finish_check(
        &mut self,
        generation: u64,
        result: Result<VerifiedManifest, UpdateError>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.update.generation {
            return;
        }
        self.update.cancel = None;
        self.update.check_in_flight = false;
        match result {
            Ok(manifest) => {
                self.update.check_retry_count = 0;
                self.update.retry_task = None;
                let installed = read_package_json_from_dir(&self.update.install_dir).ok();

                if let Some(ready) = self.update.ready.clone() {
                    if let Ok(remote_ver) = semver::Version::parse(&manifest.version) {
                        if remote_ver <= ready.version {
                            if remote_ver == ready.version && self.update.release_notes.is_none() {
                                self.update.release_notes = Some(update::notes_from_verified(
                                    &manifest,
                                    installed.as_ref(),
                                ));
                            }
                            self.update.verified = Some(manifest);
                            self.update.phase = UpdatePhase::Ready {
                                version: ready.version.to_string(),
                                staged: ready,
                            };
                            cx.notify();
                            return;
                        }
                        self.update.ready = None;
                    }
                }

                let current = update::current_version();
                let windows = WindowsVersion::current();
                match update::evaluate_manifest(
                    &manifest,
                    &current,
                    self.update.declined.as_ref(),
                    windows.as_ref(),
                ) {
                    Ok(phase) => {
                        let notes_snapshot =
                            update::notes_from_verified(&manifest, installed.as_ref());
                        self.update.verified = Some(manifest);
                        let auto = match &phase {
                            UpdatePhase::Available { version, .. } => {
                                self.update.release_notes = Some(notes_snapshot);
                                if update::should_auto_download(
                                    &self.update.prefs,
                                    version,
                                    self.update.declined.as_ref(),
                                    &self.update.auto_suppressed,
                                    &self.update.auto_started,
                                    self.update.single_instance,
                                ) {
                                    self.update.auto_started.insert(version.clone());
                                    true
                                } else {
                                    false
                                }
                            }
                            _ => {
                                self.update.release_notes = None;
                                false
                            }
                        };
                        self.update.phase = phase;
                        if auto {
                            self.start_download(cx);
                            return;
                        }
                    }
                    Err(error) => {
                        self.fail_check(error, cx);
                        return;
                    }
                }
            }
            Err(UpdateError::Cancelled) => {
                if let Some(ready) = self.update.ready.clone() {
                    self.update.phase = UpdatePhase::Ready {
                        version: ready.version.to_string(),
                        staged: ready,
                    };
                } else {
                    self.update.phase = UpdatePhase::Idle;
                }
            }
            Err(error) => {
                let schedule_retry = self.update.last_check_background
                    && update::is_transient_network_error(&error)
                    && (self.update.check_retry_count as usize) < BACKGROUND_RETRY_DELAYS.len();
                if let Some(ready) = self.update.ready.clone() {
                    self.update.phase = UpdatePhase::Ready {
                        version: ready.version.to_string(),
                        staged: ready,
                    };
                } else {
                    self.update.phase = UpdatePhase::Error {
                        message: update::message_for_error(&error),
                        retry: RetryKind::Check,
                    };
                }
                if schedule_retry {
                    let delay = BACKGROUND_RETRY_DELAYS[self.update.check_retry_count as usize];
                    self.update.check_retry_count = self.update.check_retry_count.saturating_add(1);
                    let executor = cx.background_executor().clone();
                    self.update.retry_task = Some(cx.spawn(async move |this, cx| {
                        executor.timer(delay).await;
                        let _ = this.update(cx, |view, cx| view.check_updates_background(cx));
                    }));
                }
            }
        }
        cx.notify();
    }

    /// Start the explicit download of the available version.
    pub(in crate::app) fn start_download(&mut self, cx: &mut Context<Self>) {
        if !self.update.single_instance {
            self.update.phase = UpdatePhase::Error {
                message: "Обновление уже скачивает другая копия приложения.".into(),
                retry: RetryKind::Download,
            };
            cx.notify();
            return;
        }
        let Some(manifest) = self.update.verified.clone() else {
            return;
        };
        let version = match &self.update.phase {
            UpdatePhase::Available { version, .. } => version.clone(),
            UpdatePhase::Error {
                retry: RetryKind::Download,
                ..
            } => manifest.version.clone(),
            _ => return,
        };
        let install_dir = self.update.install_dir.clone();
        let base_root = match self
            .update
            .root_override
            .clone()
            .map(Ok)
            .unwrap_or_else(updates_root)
        {
            Ok(root) => root,
            Err(error) => {
                self.update.phase = UpdatePhase::Error {
                    message: update::message_for_error(&error),
                    retry: RetryKind::Download,
                };
                cx.notify();
                return;
            }
        };
        self.update.root = Some(base_root.join(installation_id(&install_dir)));
        let installed = read_package_json_from_dir(&install_dir).ok();
        let snapshot = update::notes_from_verified(&manifest, installed.as_ref());
        let initial_total = snapshot.transfer_bytes.unwrap_or(manifest.full.size);
        if self.update.release_notes.is_none() {
            self.update.release_notes = Some(snapshot);
        }

        let current = update::current_version();
        let cancel = CancelToken::new();
        self.update.cancel = Some(cancel.clone());
        self.update.cancelling = false;
        self.update.generation = self.update.generation.wrapping_add(1);
        let generation = self.update.generation;
        self.update.download_starts = self.update.download_starts.saturating_add(1);
        let progress = Arc::new(super::update_progress::ProgressCounters::new(initial_total));
        self.update.progress = Some(progress.clone());

        let initial_bps = if self.transmission_active_for_install(cx) {
            CALL_THROTTLE_BPS
        } else {
            0
        };
        let throttle = Arc::new(AtomicU64::new(initial_bps));
        self.update.throttle_bps = Some(throttle.clone());

        self.update.phase = UpdatePhase::Downloading {
            version,
            downloaded: 0,
            total: initial_total,
        };
        cx.notify();
        if !self.update.download_task_enabled {
            return;
        }

        let runtime = self.runtime.clone();
        let phase_progress = progress.clone();
        let poll_progress = progress.clone();
        self.update.work_task = Some(cx.spawn(async move |this, cx| {
            let outcome = runtime
                .spawn(async move {
                    stage_update(StageRequest {
                        manifest: &manifest,
                        channel: update::CHANNEL,
                        current_version: &current,
                        install_dir: &install_dir,
                        installed: installed.as_ref(),
                        updates_root: &base_root,
                        cancel,
                        progress: Some(Arc::new(move |downloaded, total| {
                            progress.set(downloaded, total);
                        })),
                        phase: Some(super::update_progress::phase_counter(phase_progress)),
                        max_bytes_per_sec: Some(throttle),
                    })
                    .await
                })
                .await;
            let _ = this.update(cx, |view, cx| match outcome {
                Ok(outcome) => view.finish_download(generation, outcome, cx),
                Err(_) => view.finish_download(
                    generation,
                    StageOutcome::Failed(UpdateError::Apply("download task failed".into())),
                    cx,
                ),
            });
        }));

        let executor = cx.background_executor().clone();
        self.update.progress_task = Some(cx.spawn(async move |this, cx| loop {
            executor.timer(PROGRESS_TICK).await;
            let keep = this
                .update(cx, |view, cx| {
                    view.poll_progress(generation, &poll_progress, cx)
                })
                .unwrap_or(false);
            if !keep {
                break;
            }
        }));
    }

    /// Mirror the staging phase and counters into the visible state, and update
    /// the live call-safe download throttle cap.
    pub(in crate::app) fn poll_progress(
        &mut self,
        generation: u64,
        progress: &super::update_progress::ProgressCounters,
        cx: &mut Context<Self>,
    ) -> bool {
        if generation != self.update.generation {
            return false;
        }
        if let Some(throttle) = &self.update.throttle_bps {
            let cap = if self.transmission_active_for_install(cx) {
                CALL_THROTTLE_BPS
            } else {
                0
            };
            throttle.store(cap, Ordering::Relaxed);
        }
        let version = match &self.update.phase {
            UpdatePhase::Downloading { version, .. } | UpdatePhase::Preparing { version } => {
                version.clone()
            }
            _ => return false,
        };
        let (downloaded, total) = progress.snapshot();
        if let Some(notes) = &mut self.update.release_notes {
            if let Some(full) = notes.full_bytes {
                if total == full && notes.is_delta {
                    notes.is_delta = false;
                    notes.transfer_bytes = Some(full);
                } else if total > 0 && total < full {
                    notes.is_delta = true;
                    notes.transfer_bytes = Some(total);
                }
            }
        }
        let next = match progress.phase() {
            StagePhase::Preparing => UpdatePhase::Preparing { version },
            StagePhase::Downloading { .. } => UpdatePhase::Downloading {
                version,
                downloaded: downloaded.min(total),
                total,
            },
        };
        if super::same_visible_phase(&self.update.phase, &next) {
            return true;
        }
        self.update.phase = next;
        cx.notify();
        true
    }

    pub(in crate::app) fn finish_download(
        &mut self,
        generation: u64,
        outcome: StageOutcome,
        cx: &mut Context<Self>,
    ) {
        if generation != self.update.generation {
            return;
        }
        self.update.cancel = None;
        self.update.cancelling = false;
        self.update.progress = None;
        self.update.progress_task = None;
        self.update.throttle_bps = None;
        match outcome {
            StageOutcome::Ready(staged) => {
                if self.update.release_notes.is_none() {
                    self.update.release_notes = update::notes_from_staged(&staged);
                } else if let Some(notes) = &mut self.update.release_notes {
                    notes.is_delta =
                        matches!(staged.method, StageMethod::Delta | StageMethod::PatchV2);
                }
                self.update.ready = Some(staged.clone());
                self.update.phase = UpdatePhase::Ready {
                    version: staged.version.to_string(),
                    staged,
                };
            }
            StageOutcome::UpToDate => {
                self.update.phase = UpdatePhase::UpToDate;
            }
            StageOutcome::Failed(UpdateError::Cancelled) => {
                self.update.phase = self.available_again();
            }
            StageOutcome::Failed(error) => {
                // Allow background auto-download to retry this version on the next check
                // if the failure was a transient network error.
                if update::is_transient_network_error(&error) {
                    if let Some(manifest) = &self.update.verified {
                        self.update.auto_started.remove(&manifest.version);
                    }
                }
                self.update.phase = UpdatePhase::Error {
                    message: update::message_for_error(&error),
                    retry: RetryKind::Download,
                };
            }
        }
        cx.notify();
    }

    fn available_again(&self) -> UpdatePhase {
        match &self.update.verified {
            Some(manifest) => UpdatePhase::Available {
                version: manifest.version.clone(),
                notes: manifest.notes.clone(),
            },
            None => UpdatePhase::Idle,
        }
    }

    pub(in crate::app) fn cancel_download(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.update.cancel {
            if let Some(version) = self.update.phase.downloading_version() {
                self.update.auto_suppressed.insert(version.to_string());
            }
            cancel.cancel();
            self.update.cancelling = true;
            cx.notify();
        }
    }

    /// Remember the skipped version in `%APPDATA%` atomically.
    pub(in crate::app) fn skip_version(&mut self, cx: &mut Context<Self>) {
        let Some(version) = self
            .update
            .phase
            .offered_version()
            .and_then(|value| semver::Version::parse(value).ok())
        else {
            return;
        };
        let mut prefs = self.update.prefs.clone();
        prefs.set_declined(&version);
        if update::save_prefs(self.update.prefs_path.as_deref(), &prefs).is_err() {
            self.update.phase = UpdatePhase::Error {
                message: "Не удалось сохранить выбор версии.".into(),
                retry: RetryKind::Check,
            };
        } else {
            self.update.prefs = prefs;
            self.update.declined = Some(version);
            self.update.prefs_error = None;
            self.update.confirm_install = false;
            self.update.ready = None;
            self.update.release_notes = None;
            self.update.phase = UpdatePhase::UpToDate;
        }
        cx.notify();
    }

    /// Flip the background download switch and write the whole document.
    ///
    /// Turning auto-download ON while `Available` immediately starts the download.
    pub(in crate::app) fn toggle_auto_download(&mut self, cx: &mut Context<Self>) {
        let mut prefs = self.update.prefs.clone();
        prefs.auto_download = !prefs.auto_download;
        let turned_on = prefs.auto_download;
        self.persist_prefs(prefs, cx);
        if turned_on
            && self.update.single_instance
            && self.update.verified.is_some()
            && matches!(self.update.phase, UpdatePhase::Available { .. })
        {
            self.start_download(cx);
        }
    }

    /// Flip the install-on-next-start switch and write the whole document.
    pub(in crate::app) fn toggle_install_on_next_start(&mut self, cx: &mut Context<Self>) {
        let mut prefs = self.update.prefs.clone();
        prefs.install_on_next_start = !prefs.install_on_next_start;
        self.persist_prefs(prefs, cx);
    }

    fn persist_prefs(&mut self, prefs: UpdatePrefs, cx: &mut Context<Self>) {
        match update::save_prefs(self.update.prefs_path.as_deref(), &prefs) {
            Ok(()) => {
                self.update.declined = prefs.declined();
                self.update.prefs = prefs;
                self.update.prefs_error = None;
            }
            Err(_) => {
                self.update.prefs_error = Some("Не удалось сохранить настройки обновлений.".into())
            }
        }
        cx.notify();
    }

    /// Retry the action that failed.
    pub(in crate::app) fn retry_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let retry = match &self.update.phase {
            UpdatePhase::Error { retry, .. } => *retry,
            _ => return,
        };
        match retry {
            RetryKind::Check => self.check_updates(cx),
            RetryKind::Download => self.start_download(cx),
            RetryKind::Install => self.install_ready(window, cx),
        }
    }

    pub(in crate::app) fn toggle_update_panel(&mut self, cx: &mut Context<Self>) {
        if self.update.panel_open {
            self.close_update_panel(cx);
        } else {
            self.open_update_panel(cx);
        }
    }

    pub(in crate::app) fn open_update_panel(&mut self, cx: &mut Context<Self>) {
        self.update.panel_open = true;
        self.update.hover = false;
        cx.notify();
    }

    pub(in crate::app) fn close_update_panel(&mut self, cx: &mut Context<Self>) {
        self.update.panel_open = false;
        self.update.hover = false;
        self.update.confirm_install = false;
        cx.notify();
    }

    pub(in crate::app) fn end_update_session(&mut self) {
        self.update.panel_open = false;
        self.update.hover = false;
        self.update.confirm_install = false;
    }

    pub(crate) fn report_handshake_failure(&mut self, message: String) {
        self.update.handshake_error = Some(message.clone());
        self.error = format!("Не удалось подтвердить запуск обновления: {message}");
        self.auth.status = self.error.clone();
    }

    /// Synchronize live update download throttle and stale install-confirm
    /// prompt with active voice/screen transmission.
    #[cfg_attr(not(feature = "voxhold-media"), allow(dead_code))]
    pub(in crate::app) fn sync_voice_update_state(&mut self, cx: &mut Context<Self>) {
        let active = self.transmission_active_for_install(cx);
        if let Some(throttle) = &self.update.throttle_bps {
            let bps = if active { CALL_THROTTLE_BPS } else { 0 };
            throttle.store(bps, std::sync::atomic::Ordering::Relaxed);
        }
        if !active && self.update.confirm_install {
            self.update.confirm_install = false;
            cx.notify();
        }
    }
}
