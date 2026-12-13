//! Regressions for W4: fullscreen/tray/mic-leak fixes, leaf video/preview/mic
//! canvas isolation, ThreadPanel fixes, personal-mode server removal, reconnect
//! resync, and media retry timers.

use super::*;
use crate::test_support::{Reply, TestServer};
use gpui::{TestAppContext, VisualTestContext};
use std::time::Duration;

fn draw(visual: &mut VisualTestContext) {
    visual.update(|window, app| {
        window.refresh();
        window.draw(app).clear();
    });
    visual.run_until_parked();
}

#[cfg(feature = "voxhold-media")]
fn publication(
    channel_id: i64,
    publisher: &str,
    user_id: i64,
) -> voxhold_media::controller::Publication {
    voxhold_media::controller::Publication {
        server_id: 1,
        channel_id,
        publisher_user_id: user_id,
        publisher_connection_id: publisher.into(),
        mode: "server".into(),
        codec: "vp8".into(),
        has_audio: true,
        viewer_count: 1,
        started_at_ms: 1,
    }
}

/// Task 1.1: In fullscreen player:
/// - `panel.room_painted()` is `false` so room 20 Hz mic meter / 1 Hz clock don't repaint under fullscreen.
/// - `tray-error` / `tray-exit` still render above fullscreen when `tray_close_blocked` is true.
/// - Non-modal inline chat `editing` / `confirm_delete` do NOT block PTT/M/D/F hotkeys under fullscreen.
#[cfg(feature = "voxhold-media")]
#[gpui::test]
async fn fullscreen_clears_room_painted_renders_tray_error_and_unblocks_hotkeys(
    cx: &mut TestAppContext,
) {
    let (mut visual, view, voice) = super::voice_tests::fixture(cx);
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.channel = 7;
            v.voice_room = 7;
            v.tray_close_blocked = true;
            v.tray_notice = "Не удалось убрать окно в трей: значок Voxhold недоступен.".into();
            v.editing = Some(101);
            v.confirm_delete = Some(102);
            cx.notify();
        });
        voice.update(app, |panel, cx| {
            panel.test_attach_detached_handle();
            panel.watch(publication(7, "bob", 2), window, cx);
            panel.player_toggle_fullscreen(window, cx);
        });
    });
    draw(&mut visual);

    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.test_apply_update(
                voxhold_media::runtime::VoiceUpdate::LocalLevel {
                    level: 0.8,
                    speaking: false,
                },
                window,
                cx,
            );
            assert!(panel.fullscreen_player_active());
            assert!(
                !panel.test_room_stream_clock(),
                "fullscreen must suppress 1Hz room stream clock repaints"
            );
            assert!(
                !panel.take_leaf_only_repaint(),
                "fullscreen must suppress 20Hz mic meter repaints"
            );
        });
    });
    assert!(
        visual.debug_bounds("tray-error").is_some(),
        "tray-error banner must stay visible above fullscreen"
    );
    assert!(
        visual.debug_bounds("tray-exit").is_some(),
        "tray-exit button must stay clickable above fullscreen"
    );
    view.read_with(&*visual, |v, app| {
        assert!(
            !v.voice_keyboard_blocked(app),
            "inline chat editing/confirm_delete must not block voice hotkeys in fullscreen"
        );
    });

    // Leaving fullscreen while inline edit is open blocks voice hotkeys again,
    // and keeps room_painted accurate so floating player does not snap to PiP.
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.exit_fullscreen(window, cx);
            assert!(panel.test_room_painted());
        });
    });
    draw(&mut visual);
    view.read_with(&*visual, |v, app| {
        assert!(v.voice_keyboard_blocked(app));
    });
}

/// Task 1.2: Hiding to tray immediately stops voice preview & meter and gates
/// `voice_tab_open()` on `!hidden_to_tray`, preventing background mic capture.
/// Restoring via `show_main_window` re-syncs the preview/meter when the tab is open.
#[gpui::test]
async fn hiding_to_tray_stops_voice_preview_and_restore_resyncs(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let client = voxhold_api::Client::new("http://127.0.0.1:1").unwrap();
    let (window, view) = super::settings_tests::make_app(cx, client);
    let visual = VisualTestContext::from_window(window.into(), cx).into_mut();

    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.notification_tray.set_proc_available(true);
            v.notification_tray.set_test_add_result(true);
            v.notification_tray.register(1).unwrap();
            let focus = v.settings_entry_focus.clone();
            v.open_settings(SettingsKind::Personal, focus, window, cx);
            v.activate_settings_tab(1, window, cx);
            assert!(v.voice_tab_open());
            let epoch_before = v.voice_settings.meter_epoch;

            // Hide to tray: stops preview & meter immediately.
            assert!(!v.should_close_window(window, cx));
            assert!(v.hidden_to_tray);
            assert!(!v.voice_tab_open());
            assert_ne!(v.voice_settings.meter_epoch, epoch_before);
            let session = v.session_generation;
            let epoch = v.voice_settings.meter_epoch;
            assert!(
                !v.voice_meter_tick(epoch, session, cx),
                "meter tick must stop while hidden in tray"
            );

            // Restore from tray: re-arms meter & preview when Voice tab is open.
            let epoch_hidden = v.voice_settings.meter_epoch;
            v.show_main_window(window, cx);
            assert!(!v.hidden_to_tray);
            assert!(v.voice_tab_open());
            assert_ne!(
                v.voice_settings.meter_epoch, epoch_hidden,
                "restore_from_tray must restart voice meter/preview"
            );
        });
    });
}

/// Task 2.2: Frames 2..N of video, local screen preview, and non-speaking-edge
/// mic level updates repaint ONLY the leaf child entities without triggering
/// `Voxhold::render`.
#[cfg(feature = "voxhold-media")]
#[gpui::test]
async fn high_frequency_video_preview_and_mic_updates_bypass_voxhold_render(
    cx: &mut TestAppContext,
) {
    use voxhold_media::controller::Participant;
    use voxhold_media::publisher::{Phase, Sharing};
    use voxhold_media::runtime::VoiceUpdate;
    use voxhold_media::screen_capture::PreviewFrame;

    let (mut visual, view, voice) = super::voice_tests::fixture_with(cx, None, true);
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.test_attach_detached_handle();
            panel.test_set_call(
                7,
                crate::voice_room::CallPhase::Connected,
                vec![Participant {
                    server_id: 1,
                    channel_id: 7,
                    user_id: 1,
                    connection_id: "alice".into(),
                    ..Default::default()
                }],
                vec![],
            );
            panel.test_apply_update(
                VoiceUpdate::SelfConnection(Some("alice".into())),
                window,
                cx,
            );
            panel.watch(publication(7, "bob", 2), window, cx);
            panel.test_set_screen_sharing(Sharing {
                phase: Phase::Live,
                live: true,
                ..Sharing::default()
            });
        });
    });
    draw(&mut visual);

    let selection = voice
        .read_with(&*visual, |panel, _| panel.test_watching_selection())
        .expect("watching selection");
    let executor = visual.update(|_, app| app.background_executor().clone());

    // Push frame 1 (transitions `frame` from None -> Some, clearing status overlay)
    // and preview 1, then settle.
    visual.update(|_, app| {
        voice.update(app, |panel, _| {
            panel.test_push_player_frame(selection, 64, 36);
            panel.test_push_screen_preview(PreviewFrame {
                width: 8,
                height: 8,
                bgra: vec![0x30; 8 * 8 * 4],
            });
        });
    });
    visual.run_until_parked();
    draw(&mut visual);

    let renders_before = view.read_with(&*visual, |v, _| v.render_count);

    // Push 5 subsequent video frames, 5 preview frames, and 5 mic level ticks
    // (without changing `local_speaking`).
    for i in 0..5_u8 {
        executor.advance_clock(Duration::from_millis(16));
        visual.run_until_parked();
        visual.update(|window, app| {
            voice.update(app, |panel, cx| {
                panel.test_push_player_frame(selection, 64, 36);
                panel.test_push_screen_preview(PreviewFrame {
                    width: 8,
                    height: 8,
                    bgra: vec![0x40 + i; 8 * 8 * 4],
                });
                panel.test_apply_update(
                    VoiceUpdate::LocalLevel {
                        level: 0.1 + 0.1 * f64::from(i),
                        speaking: false,
                    },
                    window,
                    cx,
                );
            });
        });
        visual.run_until_parked();
    }

    let renders_after = view.read_with(&*visual, |v, _| v.render_count);
    assert_eq!(
        renders_after, renders_before,
        "subsequent video, screen preview, and mic level frames must NOT trigger Voxhold::render"
    );
}

/// Task 4.1: ThreadPanel gates read marks on active/visible window, schedules
/// retry wakeup on failure, uses current theme Palette and `self_user_id`, and
/// bounds `messages` (1000) and `deleted` (4096).
#[gpui::test]
async fn thread_panel_read_gate_retry_theme_own_and_bounds(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let server = TestServer::spawn(vec![
        Reply::new(503, "{\"error\":\"retry\"}").with_path("/api/v1/channels/7/threads/10"),
        Reply::new(204, "").with_path("/api/v1/channels/7/threads/10"),
    ]);
    let client = voxhold_api::Client::new(&server.base).unwrap();
    let (window, view) = super::settings_tests::make_app(cx, client.clone());
    let visual = VisualTestContext::from_window(window.into(), cx).into_mut();

    let root: voxhold_api::Message = serde_json::from_value(serde_json::json!({
        "id": 10,
        "channel_id": 7,
        "content": "root",
        "author": {"user_id": 1, "username": "alice"},
        "created_at": 1,
        "revision": 1
    }))
    .unwrap();

    let thread = visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.self_user_id = 42;
            v.apply_theme(crate::theme::ThemeMode::Light, cx);
            v.window_active = false;
            v.channels = vec![voxhold_api::Channel {
                id: 7,
                name: "general".into(),
                kind: "text".into(),
                permissions: 3,
                ..Default::default()
            }];
            v.server = 1;
            v.channel = 7;
            v.access_pending = false;
            let owner = cx.entity().downgrade();
            let rt = v.runtime.clone();
            let drafts = v.drafts.clone();
            let palette = v.palette;
            let can_mark = v.can_mark_thread_read();
            let panel = cx.new(|cx| {
                let mut t = crate::thread_panel::ThreadPanel::new(
                    client, rt, 1, 7, root, true, 0, drafts, window, cx,
                );
                t.set_context(false, owner, 0);
                t.set_read_allowed(can_mark);
                t.set_self_user_id(42);
                t.set_palette(palette);
                t
            });
            v.thread = Some(panel.clone());
            v.show_thread = true;
            panel
        })
    });

    // Inactive window must NOT send mark_thread_read.
    visual.update(|_, app| {
        thread.update(app, |t, cx| t.mark_visible(55, cx));
    });
    visual.run_until_parked();
    assert!(
        server.requests().is_empty(),
        "inactive window must not mark thread read"
    );

    // Activating the window flushes pending read; 503 schedules 5s retry timer.
    visual.update(|_, app| {
        view.update(app, |v, cx| {
            v.window_active = true;
            v.retry_thread_read(cx);
        });
    });
    for _ in 0..50 {
        visual.run_until_parked();
        if !server.requests().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.requests().len(), 1);
    assert_eq!(thread.read_with(&*visual, |t, _| t.test_read()), 0);

    let executor = visual.update(|_, app| app.background_executor().clone());
    executor.advance_clock(Duration::from_secs(6));
    for _ in 0..50 {
        visual.run_until_parked();
        if thread.read_with(&*visual, |t, _| t.test_read()) == 55 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        thread.read_with(&*visual, |t, _| t.test_read()),
        55,
        "retry wakeup timer must retry mark_thread_read after 5s"
    );

    // Verify theme Palette, self_user_id, and bounded messages/deleted.
    visual.update(|_, app| {
        thread.update(app, |t, cx| {
            assert!(t.test_palette().light);
            assert_eq!(t.test_self_user_id(), 42);
            let page = voxhold_api::MessagePage {
                messages: (100..1350)
                    .map(|id| {
                        serde_json::from_value(serde_json::json!({
                            "id": id,
                            "channel_id": 7,
                            "thread_root_id": 10,
                            "content": "msg",
                            "author": {"user_id": 2, "username": "bob"},
                            "created_at": id,
                            "revision": 1
                        }))
                        .unwrap()
                    })
                    .collect(),
                pagination: Default::default(),
            };
            t.apply_page_for_test(page, 0, None, false);
            assert_eq!(t.messages().len(), 1000, "thread messages capped at 1000");

            for id in 1..=4200 {
                t.remove_message(id, cx);
            }
            assert_eq!(
                t.test_deleted_len(),
                4096,
                "thread deleted tombstones capped at 4096"
            );
        });
    });
}

/// Task 4.2: Background server kick/delete while in personal DMs or creating a
/// group must preserve `personal_mode`, open `conversation`, and `creator`.
#[gpui::test]
async fn server_kick_in_personal_mode_preserves_open_dm_and_creator(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let client = voxhold_api::Client::new("http://127.0.0.1:1").unwrap();
    let (window, view) = super::settings_tests::make_app(cx, client);
    let visual = VisualTestContext::from_window(window.into(), cx).into_mut();

    let s1 = voxhold_api::Server {
        id: 1,
        name: "One".into(),
        role: "member".into(),
    };
    let s2 = voxhold_api::Server {
        id: 2,
        name: "Two".into(),
        role: "member".into(),
    };
    let dm = voxhold_api::Conversation {
        id: 55,
        direct: true,
        ..Default::default()
    };
    let dm_msg: voxhold_api::Message = serde_json::from_value(serde_json::json!({
        "id": 900,
        "conversation_id": 55,
        "content": "keep me",
        "author": {"user_id": 2, "username": "bob"},
        "created_at": 1,
        "revision": 1
    }))
    .unwrap();

    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.self_user_id = 1;
            v.servers = vec![s1, s2];
            v.server = 1;
            v.personal_mode = true;
            v.personal_return = Some((1, 7));
            v.conversation = Some(dm);
            v.channel = 55;
            v.messages = vec![dm_msg];
            v.messaging.creator = Some(crate::messages::Creator::new(window, cx));

            v.deliver_test_events(
                vec![voxhold_api::RealtimeEvent {
                    kind: "server.member_removed".into(),
                    data: serde_json::json!({"server_id": 1, "user_id": 1}),
                    ..Default::default()
                }],
                window,
                cx,
            );

            assert!(v.personal_mode, "personal_mode must stay active");
            assert_eq!(
                v.conversation.as_ref().map(|c| c.id),
                Some(55),
                "open DM must not be closed"
            );
            assert_eq!(v.channel, 55);
            assert_eq!(v.messages.len(), 1);
            assert!(
                v.messaging.creator.is_some(),
                "active group creator must not be cleared"
            );
            assert_eq!(v.server, 2, "fallback server updated to remaining server");
            assert_eq!(v.personal_return, Some((2, 0)));
        });
    });
}

/// Task 4.3: Reconnect refreshes recents and servers everywhere, and
/// `presence.snapshot` drops stale servers.
#[gpui::test]
async fn reconnect_refreshes_recents_and_servers_and_presence_replaces_snapshot(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| gpui_component::init(cx));
    let client = voxhold_api::Client::new("http://127.0.0.1:1").unwrap();
    let (window, view) = super::settings_tests::make_app(cx, client);
    let visual = VisualTestContext::from_window(window.into(), cx).into_mut();

    visual.update(|_, app| {
        view.update(app, |v, _| {
            v.server = 1;
            v.conversation = None;
            let effect = v.apply_realtime_event("native.reconnected", &serde_json::json!({}));
            assert!(effect.recents, "reconnect must refresh recents outside DMs");
            assert!(effect.servers, "reconnect must refresh servers list");
            assert!(effect.access);

            v.apply_realtime_event(
                "presence.snapshot",
                &serde_json::json!({"servers": [{"server_id": 1, "online_user_ids": [10]}, {"server_id": 99, "online_user_ids": [20]}]}),
            );
            assert!(v.online_by_server.contains_key(&99));
            v.apply_realtime_event(
                "presence.snapshot",
                &serde_json::json!({"servers": [{"server_id": 1, "online_user_ids": [10]}]}),
            );
            assert!(
                !v.online_by_server.contains_key(&99),
                "presence.snapshot must drop stale servers"
            );
        });
    });
    let _ = window;
}

/// Task 3.3: Clicking a link opens asynchronously without blocking and validates schemes.
#[test]
fn open_url_validates_synchronously() {
    assert!(crate::open_url::open("javascript:alert(1)").is_err());
    assert!(crate::open_url::open("file:///C:/Windows/win.ini").is_err());
}

/// Task 3.4: History date/time caching produces identical local dates/times across repeated rows.
#[test]
fn history_row_meta_caches_local_parts() {
    let make = |id: i64, ts: i64| -> voxhold_api::Message {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "channel_id": 1,
            "content": "hi",
            "author": {"user_id": 5, "username": "u"},
            "created_at": ts,
            "revision": 1
        }))
        .unwrap()
    };
    let msgs = vec![
        make(1, 1_700_000_000),
        make(2, 1_700_000_030),
        make(3, 1_700_090_000),
    ];
    let meta = crate::history::row_meta(&msgs, "text", 0);
    assert_eq!(meta.len(), 3);
    assert!(meta[0].date.is_some());
    assert!(meta[1].grouped);
    assert!(meta[1].date.is_none());
    assert!(!meta[2].grouped);
    assert!(meta[2].date.is_some());
    assert_eq!(
        crate::history::format_time(1_700_000_000),
        crate::history::format_time(1_700_000_010)
    );
}

/// Task 4.4: Failed thumbnails and avatar fetches schedule retry wakeup timers.
#[gpui::test]
async fn thumb_and_avatar_failures_schedule_retry_wakeups(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let client = voxhold_api::Client::new("http://127.0.0.1:1").unwrap();
    let (window, view) = super::settings_tests::make_app(cx, client);
    let visual = VisualTestContext::from_window(window.into(), cx).into_mut();

    visual.update(|window, app| {
        view.update(app, |v, cx| {
            let key = crate::media::ThumbKey::new(&"a".repeat(32), 64.0, 64.0);
            v.media.thumb_retry(&key.id, Some(429));
            v.ensure_thumb_timer(&[key], window, cx);
            assert!(v.thumb_wake_at.is_some(), "thumb failure schedules wakeup");

            v.roster.failures.insert(
                77,
                (
                    "v1".into(),
                    std::time::Instant::now() + std::time::Duration::from_secs(20),
                ),
            );
            v.ensure_avatar_retry_timer(window, cx);
            assert!(
                v.roster.failure_wake_at.is_some(),
                "avatar failure schedules wakeup"
            );
        });
    });
}

/// Integration: output route hint resolves `eCommunications` default and flags
/// virtual audio mixers (VoiceMeeter / FxSound), and hiding/showing VoicePanel
/// syncs video decode pause without errors.
#[cfg(feature = "voxhold-media")]
#[gpui::test]
async fn mixer_route_hint_and_tray_video_pause_integration(cx: &mut TestAppContext) {
    let devices = vec![
        crate::voice_settings::Device {
            id: "{comm-headphones}".into(),
            name: "Headphones (USB Audio)".into(),
            input: false,
        },
        crate::voice_settings::Device {
            id: "{vm-vaio}".into(),
            name: "VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)".into(),
            input: false,
        },
    ];
    let default_hint = Voxhold::format_output_route_hint(
        "",
        &devices,
        Some(("{comm-headphones}", "Headphones (USB Audio)")),
    )
    .expect("default comm hint");
    assert!(default_hint.contains("По умолчанию (Связь): Headphones (USB Audio)"));
    assert!(!default_hint.contains("виртуальный микшер"));

    let mixer_hint =
        Voxhold::format_output_route_hint("{vm-vaio}", &devices, None).expect("virtual mixer hint");
    assert!(mixer_hint.contains("виртуальный микшер"));

    let (visual, _view, voice) = super::voice_tests::fixture(cx);
    visual.update(|window, app| {
        voice.update(app, |panel, _| {
            panel.test_attach_detached_handle();
            panel.on_window_hidden(window);
            panel.on_window_shown(true, window);
        });
    });
}
