//! Regressions for visible changelog across all phases, new UI surfaces
//! (header badge, settings tab, auth banner), background retries, `confirm_install`
//! clearing, and pre-flight install writability checks.

use super::{draw, make_app, staged_update, verified_manifest};
use crate::app::update_install::check_install_writability;
use crate::update::{self, ReleaseNotesSnapshot, UpdatePhase};
use gpui::{px, size, TestAppContext, VisualTestContext};
use voxhold_update::error::UpdateError;
use voxhold_update::manifest::{FullPackage, Manifest, SetupPackage};
use voxhold_update::stage::{
    ReadyMarker, StageMethod, StageOutcome, APP_DIR, MANIFEST_FILE, PACKAGE_FILE, READY_FILE,
    SIGNATURE_FILE,
};

#[gpui::test]
async fn changelog_persists_across_downloading_preparing_ready_and_cold_start(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| gpui_component::init(cx));
    let (window, view, dir) = make_app(cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx).into_mut();

    // 1. Check -> Available -> auto-download keeps release_notes through Downloading & Preparing.
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.prefs.auto_download = true;
            v.update.download_task_enabled = false;
            v.update.phase = UpdatePhase::Checking;
            let generation = v.update.generation;
            v.finish_check(generation, Ok(verified_manifest("9.9.9")), cx);
            v.update.release_notes = Some(ReleaseNotesSnapshot {
                version: "9.9.9".into(),
                published_at: "2026-12-01T12:00:00Z".into(),
                notes: "## Новое\n- Быстрый **VXZS** дифф".into(),
                transfer_bytes: Some(1_500_000),
                full_bytes: Some(25_000_000),
                is_delta: true,
            });
            v.update.panel_open = true;
            cx.notify();
        });
        let _ = window;
    });
    draw(&mut visual);
    assert!(visual.debug_bounds("update-notes").is_some());
    assert!(visual.debug_bounds("update-transfer-savings").is_some());

    // Preparing keeps changelog visible.
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.phase = UpdatePhase::Preparing {
                version: "9.9.9".into(),
            };
            cx.notify();
        });
        let _ = window;
    });
    draw(&mut visual);
    assert!(visual.debug_bounds("update-notes").is_some());

    // Ready keeps changelog AND shows update-skip button.
    let staged = staged_update(&dir);
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.phase = UpdatePhase::Ready {
                version: "9.9.9".into(),
                staged: staged.clone(),
            };
            cx.notify();
        });
        let _ = window;
    });
    draw(&mut visual);
    assert!(visual.debug_bounds("update-notes").is_some());
    assert!(visual.debug_bounds("update-skip").is_some());

    // 2. Cold-start scan loads notes directly from staged `manifest.json`.
    let source = dir.join("cold-src");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("Voxhold.exe"), b"app").unwrap();
    let packed = voxhold_update::package::pack_with_index(&source, "9.9.9").unwrap();
    let cold_staging = dir.join("cold-updates").join("9.9.9");
    voxhold_update::package::unpack(&packed.bytes, &cold_staging.join(APP_DIR)).unwrap();
    std::fs::write(cold_staging.join(PACKAGE_FILE), &packed.bytes).unwrap();
    let manifest = Manifest {
        schema: 1,
        channel: update::CHANNEL.into(),
        version: "9.9.9".into(),
        min_windows: "10.0.19041".into(),
        published_at: "2026-12-01T12:00:00Z".into(),
        notes: "## Холодный старт\n- Заметки из диска".into(),
        authenticode: false,
        full: FullPackage {
            url: "https://example.invalid/full.zip".into(),
            size: packed.size(),
            sha256: packed.sha256.clone(),
            package_sha256: packed.sha256.clone(),
        },
        setup: SetupPackage {
            url: "https://example.invalid/Setup.exe".into(),
            size: 10,
            sha256: "b".repeat(64),
        },
        deltas: Vec::new(),
    };
    let raw = manifest.to_json();
    let (priv_k, _) = voxhold_update::verify::generate_keypair().unwrap();
    let sig = voxhold_update::verify::sign_bytes(&priv_k, &raw).unwrap();
    std::fs::write(cold_staging.join(MANIFEST_FILE), &raw).unwrap();
    std::fs::write(cold_staging.join(SIGNATURE_FILE), sig.as_bytes()).unwrap();
    let marker = ReadyMarker {
        version: "9.9.9".into(),
        package_sha256: packed.sha256,
        install_dir: dir.join("install").to_string_lossy().into_owned(),
        created_at: 1,
        method: StageMethod::Full,
        fallback_reason: None,
        manifest_sha256: voxhold_update::package::sha256_hex(&raw),
        manifest_signature: sig,
    };
    std::fs::write(
        cold_staging.join(READY_FILE),
        serde_json::to_vec(&marker).unwrap(),
    )
    .unwrap();
    let mut cold_staged = staged;
    cold_staged.staging_dir = cold_staging.clone();
    cold_staged.app_dir = cold_staging.join(APP_DIR);

    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.release_notes = None;
            v.apply_startup_scan_auto(
                update::StartupScan {
                    root: Some(dir.join("cold-updates")),
                    ready: Some(cold_staged),
                    error: None,
                    warning: None,
                },
                false,
                cx,
            );
        });
        let _ = window;
    });
    view.read_with(&*visual, |v, _| {
        let snap = v.update.release_notes.as_ref().expect("cold-start notes");
        assert!(snap.notes.contains("Заметки из диска"));
    });
}

#[gpui::test]
async fn toggling_auto_download_on_while_available_starts_download(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let (window, view, _dir) = make_app(cx);
    let visual = VisualTestContext::from_window(window.into(), cx).into_mut();
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.prefs.auto_download = false;
            v.update.download_task_enabled = false;
            v.update.verified = Some(verified_manifest("9.9.9"));
            v.update.phase = UpdatePhase::Available {
                version: "9.9.9".into(),
                notes: "Заметки".into(),
            };
            v.toggle_auto_download(cx);
        });
        let _ = window;
    });
    view.read_with(&*visual, |v, _| {
        assert!(v.update.prefs.auto_download);
        assert_eq!(v.update.download_starts, 1);
        assert!(matches!(v.update.phase, UpdatePhase::Downloading { .. }));
    });
}

#[gpui::test]
async fn ready_phase_survives_same_version_check_and_updates_for_newer_version(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| gpui_component::init(cx));
    let (window, view, dir) = make_app(cx);
    let visual = VisualTestContext::from_window(window.into(), cx).into_mut();
    let staged = staged_update(&dir);
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.prefs.auto_download = false;
            v.update.ready = Some(staged.clone());
            v.update.phase = UpdatePhase::Ready {
                version: "9.9.9".into(),
                staged: staged.clone(),
            };
            // Periodic check returns same 9.9.9 -> Ready must stay!
            v.update.generation = 1;
            v.finish_check(1, Ok(verified_manifest("9.9.9")), cx);
            assert!(matches!(v.update.phase, UpdatePhase::Ready { .. }));

            // Network error while Ready -> Ready must stay and retry scheduled!
            v.update.last_check_background = true;
            v.finish_check(1, Err(UpdateError::Network("offline".into())), cx);
            assert!(matches!(v.update.phase, UpdatePhase::Ready { .. }));
            assert_eq!(v.update.check_retry_count, 1);

            // Newer 10.0.0 arrives -> transitions to Available!
            v.finish_check(1, Ok(verified_manifest("10.0.0")), cx);
        });
        let _ = window;
    });
    view.read_with(&*visual, |v, _| {
        assert!(matches!(
            &v.update.phase,
            UpdatePhase::Available { version, .. } if version == "10.0.0"
        ));
    });
}

#[gpui::test]
async fn transient_network_download_failure_allows_auto_download_retry(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let (window, view, _dir) = make_app(cx);
    let visual = VisualTestContext::from_window(window.into(), cx).into_mut();
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.prefs.auto_download = true;
            v.update.download_task_enabled = false;
            v.update.phase = UpdatePhase::Checking;
            let gen = v.update.generation;
            v.finish_check(gen, Ok(verified_manifest("9.9.9")), cx);
            assert!(v.update.auto_started.contains("9.9.9"));

            let dl_gen = v.update.generation;
            v.finish_download(
                dl_gen,
                StageOutcome::Failed(UpdateError::Network("reset".into())),
                cx,
            );
            assert!(
                !v.update.auto_started.contains("9.9.9"),
                "transient network error must not lock out auto-download forever"
            );

            // notify_network_online restarts download immediately!
            v.notify_network_online(cx);
        });
        let _ = window;
    });
    view.read_with(&*visual, |v, _| {
        assert_eq!(v.update.download_starts, 2);
        assert!(matches!(v.update.phase, UpdatePhase::Downloading { .. }));
    });
}

#[gpui::test]
async fn confirm_install_clears_on_close_logout_and_ended_call(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let (window, view, dir) = make_app(cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx).into_mut();
    let staged = staged_update(&dir);
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.phase = UpdatePhase::Ready {
                version: "9.9.9".into(),
                staged: staged.clone(),
            };
            v.update.panel_open = true;
            v.update.confirm_install = true;
            cx.notify();
        });
        let _ = window;
    });
    draw(&mut visual);

    // Closing the panel clears confirm_install.
    visual.update(|window, app| {
        view.update(app, |v, cx| v.close_update_panel(cx));
        let _ = window;
    });
    view.read_with(&*visual, |v, _| assert!(!v.update.confirm_install));

    // Ending session clears confirm_install.
    visual.update(|window, app| {
        view.update(app, |v, _| {
            v.update.confirm_install = true;
            v.end_update_session();
        });
        let _ = window;
    });
    view.read_with(&*visual, |v, _| assert!(!v.update.confirm_install));

    // Ending an active call/screen share clears confirm_install.
    #[cfg(feature = "voxhold-media")]
    {
        visual.update(|window, app| {
            view.update(app, |v, cx| {
                v.channels.push(voxhold_api::Channel {
                    id: 7,
                    name: "voice".into(),
                    kind: "voice".into(),
                    permissions: 1,
                    ..Default::default()
                });
                v.server = 1;
                v.open_voice_room(7, window, cx);
                let voice = v.voice.clone().unwrap();
                voice.update(cx, |panel, cx| {
                    panel.test_attach_detached_handle();
                    panel.test_set_call(7, crate::voice_room::CallPhase::Connected, vec![], vec![]);
                    cx.notify();
                });
                v.update.confirm_install = true;
                v.sync_voice_update_state(cx);
                assert!(v.update.confirm_install);

                v.abandon_voice(window, cx);
                assert!(!v.update.confirm_install);
            });
        });
    }
}

#[gpui::test]
async fn surfaces_render_header_badge_settings_tab_and_auth_banner(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let (window, view, dir) = make_app(cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx).into_mut();
    let staged = staged_update(&dir);
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.release_notes = Some(ReleaseNotesSnapshot {
                version: "9.9.9".into(),
                published_at: "2026-12-01T12:00:00Z".into(),
                notes: "## Список изменений\n- Новый патч".into(),
                transfer_bytes: Some(1_024 * 1024),
                full_bytes: Some(24 * 1024 * 1024),
                is_delta: true,
            });
            v.update.phase = UpdatePhase::Ready {
                version: "9.9.9".into(),
                staged: staged.clone(),
            };
            let _badge = v.update_header_badge(cx);
            assert!(v.render_auth_update_banner(cx).is_some());

            v.personal = Some(crate::personal_settings::PersonalSettings::new(window, cx));
            v.personal.as_mut().unwrap().dialog.active = 3;
            v.active_settings = Some(crate::app::SettingsKind::Personal);
        });
    });
    visual.simulate_resize(size(px(800.), px(600.)));
    draw(&mut visual);
    visual.update(|_window, app| {
        view.update(app, |v, cx| {
            v.active_settings = None;
            v.update.phase = UpdatePhase::Error {
                message: "Нет прав".into(),
                retry: update::RetryKind::Install,
            };
            assert!(v.render_auth_update_banner(cx).is_some());

            v.update.phase = UpdatePhase::UpToDate;
            assert!(v.render_auth_update_banner(cx).is_none());
        });
    });
    draw(&mut visual);
}

#[test]
fn preflight_writability_rejects_drive_root_and_missing_dirs() {
    let temp = std::env::temp_dir().join(format!(
        "voxhold-preflight-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let writable = temp.join("install");
    std::fs::create_dir_all(&writable).unwrap();
    assert!(check_install_writability(&writable));

    let missing = temp.join("does-not-exist");
    assert!(!check_install_writability(&missing));

    #[cfg(windows)]
    assert!(!check_install_writability(std::path::Path::new("C:\\")));

    let _ = std::fs::remove_dir_all(&temp);
}

#[gpui::test]
async fn integration_wires_updates_tab_badge_and_call_throttle(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use voxhold_update::download::CALL_THROTTLE_BPS;

    cx.update(|cx| gpui_component::init(cx));
    let (window, view, dir) = make_app(cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx).into_mut();
    let staged = staged_update(&dir);
    let throttle = Arc::new(AtomicU64::new(0));

    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.update.throttle_bps = Some(throttle.clone());
            v.update.phase = UpdatePhase::Ready {
                version: "9.9.9".into(),
                staged: staged.clone(),
            };
            // On auth screen, the update banner renders.
            assert!(v.render_auth_update_banner(cx).is_some());

            // Enter workspace and open Settings -> tab 3 ("Обновления").
            v.client = Some(voxhold_api::Client::new("http://127.0.0.1:1").unwrap());
            v.personal = Some(crate::personal_settings::PersonalSettings::new(window, cx));
            let focus = v.settings_entry_focus.clone();
            v.open_settings(crate::app::SettingsKind::Personal, focus, window, cx);
            v.activate_settings_tab(3, window, cx);
            v.sync_voice_update_state(cx);
        });
    });
    draw(&mut visual);

    assert!(
        visual.debug_bounds("settings-updates-tab").is_some(),
        "4th Settings tab must mount settings-updates-tab"
    );
    assert!(
        visual.debug_bounds("update-header-badge").is_some(),
        "header must render update-header-badge when Ready"
    );
    assert_eq!(throttle.load(Ordering::Relaxed), 0);

    #[cfg(feature = "voxhold-media")]
    {
        visual.update(|window, app| {
            view.update(app, |v, cx| {
                v.close_settings(false, window, cx);
                v.channels.push(voxhold_api::Channel {
                    id: 7,
                    name: "voice".into(),
                    kind: "voice".into(),
                    permissions: 1,
                    ..Default::default()
                });
                v.server = 1;
                v.open_voice_room(7, window, cx);
                let voice = v.voice.clone().unwrap();
                voice.update(cx, |panel, cx| {
                    panel.test_attach_detached_handle();
                    panel.test_set_call(7, crate::voice_room::CallPhase::Connected, vec![], vec![]);
                    cx.notify();
                });
                v.sync_voice_update_state(cx);
            });
        });
        assert_eq!(
            throttle.load(Ordering::Relaxed),
            CALL_THROTTLE_BPS,
            "active voice call must throttle update downloads to CALL_THROTTLE_BPS"
        );
    }
}

#[gpui::test]
async fn superseded_ready_clears_stale_ready_on_subsequent_error(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let (window, view, dir) = make_app(cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx).into_mut();
    let staged = staged_update(&dir);
    let manifest = verified_manifest("10.0.0");
    visual.update(|_window, app| {
        view.update(app, |v, cx| {
            v.update.prefs.auto_download = false;
            v.update.ready = Some(staged.clone());
            v.update.phase = UpdatePhase::Ready {
                version: staged.version.to_string(),
                staged,
            };
            let gen = v.update.generation;
            v.finish_check(gen, Ok(manifest), cx);
            assert!(v.update.ready.is_none(), "superseded ready must be cleared");
            assert!(matches!(v.update.phase, UpdatePhase::Available { .. }));

            v.finish_check(gen, Err(voxhold_update::UpdateError::Cancelled), cx);
            assert!(
                !matches!(v.update.phase, UpdatePhase::Ready { .. }),
                "subsequent error/cancel must not resurrect superseded Ready"
            );
        });
    });
}
