//! GPUI regressions for overlay occlusion, top-layer fullscreen player z-order,
//! deferred update tooltip gating, member-volume slider drag, and PiP controls.

use super::super::*;
use gpui::{point, px, Modifiers, MouseButton, TestAppContext, VisualTestContext};

fn draw(visual: &mut VisualTestContext) {
    visual.update(|window, app| {
        window.refresh();
        window.draw(app).clear();
    });
    visual.run_until_parked();
}

fn center_of(visual: &mut VisualTestContext, id: &'static str) -> gpui::Point<gpui::Pixels> {
    let bounds = visual
        .debug_bounds(id)
        .unwrap_or_else(|| panic!("{id} must be painted"));
    point(
        bounds.origin.x + bounds.size.width / 2.0,
        bounds.origin.y + bounds.size.height / 2.0,
    )
}

fn click_at(visual: &mut VisualTestContext, position: gpui::Point<gpui::Pixels>) {
    visual.simulate_mouse_move(position, None, Modifiers::default());
    visual.simulate_click(position, Modifiers::default());
    draw(visual);
}

#[cfg(feature = "voxhold-media")]
fn text_message(id: i64, channel_id: i64, content: &str) -> serde_json::Value {
    let mut json = super::super::tests::message_json(id, 1, content);
    json["channel_id"] = serde_json::json!(channel_id);
    json
}

#[cfg(feature = "voxhold-media")]
fn audio_publication(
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

/// 1) When the fullscreen stream player is open, it sits in the top layer
/// above header/messages/tooltips, clears stale hover state, gates the
/// deferred update tooltip, and occludes hover & clicks underneath.
#[cfg(feature = "voxhold-media")]
#[gpui::test]
async fn fullscreen_player_occludes_underlying_hover_tooltips_and_clicks(cx: &mut TestAppContext) {
    let (mut visual, view, voice) = super::super::voice_tests::fixture(cx);
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.channel = 9;
            v.update.phase = crate::update::UpdatePhase::Available {
                version: "0.2.0".into(),
                notes: "Release".into(),
            };
            v.apply_realtime_event("message.created", &text_message(101, 9, "hello"));
            cx.notify();
        });
        let _ = window;
    });
    draw(&mut visual);

    let icon_pt = center_of(&mut visual, "update-icon");
    let msg_pt = center_of(&mut visual, "message-row-101");

    // Seed stale hover states before entering fullscreen; opening fullscreen
    // must immediately clear them and keep update-tooltip hidden.
    visual.update(|window, app| {
        view.update(app, |v, _| {
            v.update.hover = true;
            v.hovered_message = 101;
        });
        voice.update(app, |panel, cx| {
            panel.test_attach_detached_handle();
            panel.watch(audio_publication(7, "bob-screen", 2), window, cx);
            panel.player_toggle_fullscreen(window, cx);
        });
    });
    draw(&mut visual);

    let fs_bounds = visual
        .debug_bounds("stream-fullscreen-player")
        .expect("fullscreen player must be painted");
    assert_eq!(f32::from(fs_bounds.origin.x), 0.0);
    assert_eq!(f32::from(fs_bounds.origin.y), 0.0);
    assert!(
        visual.debug_bounds("update-tooltip").is_none(),
        "deferred update-tooltip must not paint over fullscreen player"
    );
    view.read_with(&*visual, |v, _| {
        assert!(!v.update.hover, "stale update hover cleared in fullscreen");
        assert_eq!(
            v.hovered_message, 0,
            "stale hovered_message cleared in fullscreen"
        );
    });

    // Hovering and clicking where the underlying update icon and message sit
    // must be occluded by stream-fullscreen-player.
    visual.simulate_mouse_move(icon_pt, None, Modifiers::default());
    draw(&mut visual);
    assert!(
        visual.debug_bounds("update-tooltip").is_none(),
        "hovering over update-icon bounds under fullscreen must not paint update-tooltip"
    );
    view.read_with(&*visual, |v, _| {
        assert!(!v.update.hover, "update-icon hover blocked by fullscreen");
    });

    click_at(&mut visual, icon_pt);
    view.read_with(&*visual, |v, _| {
        assert!(
            !v.update.panel_open,
            "clicking update-icon bounds under fullscreen must not open update panel"
        );
    });

    visual.simulate_mouse_move(msg_pt, None, Modifiers::default());
    draw(&mut visual);
    view.read_with(&*visual, |v, _| {
        assert_eq!(
            v.hovered_message, 0,
            "hovering message bounds under fullscreen must not hover underlying message"
        );
    });
}

/// 2) Dragging the member-volume slider keeps updating even when the cursor
/// moves vertically off the narrow track over member-menu or outside onto
/// overlay-backdrop, and mouse-up ends the drag cleanly without dismissing.
#[gpui::test]
async fn member_volume_drag_tracks_across_menu_and_overlay_backdrop(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let client = voxhold_api::Client::new("http://127.0.0.1:1").unwrap();
    let (window, view) = super::super::settings_tests::make_app(cx, client);
    let mut visual = VisualTestContext::from_window(window.into(), cx).into_mut();

    visual.update(|_, app| {
        view.update(app, |v, cx| {
            v.voice_settings.path = None;
            v.voice_settings.prefs.user_volumes.insert(2, 100);
            v.members = vec![
                voxhold_api::Member {
                    user_id: 1,
                    username: "owner".into(),
                    role: "owner".into(),
                    ..Default::default()
                },
                voxhold_api::Member {
                    user_id: 2,
                    username: "bob".into(),
                    role: "member".into(),
                    ..Default::default()
                },
            ];
            v.member_menu = Some(MemberMenu {
                user_id: 2,
                x: 200.0,
                y: 200.0,
                profile: None,
                profile_result: None,
                voice: true,
                confirm_block: false,
                confirm_ban: false,
            });
            cx.notify();
        });
    });
    draw(&mut visual);

    let track = view
        .read_with(&*visual, |v, _| v.test_slider_track("member-volume"))
        .expect("member-volume track must be measured");
    let track_bounds = visual
        .debug_bounds("member-volume-track")
        .expect("member-volume-track must be painted");
    let menu_bounds = visual
        .debug_bounds("member-menu")
        .expect("member-menu must be painted");

    let start = point(
        px(track.origin_x + track.width / 2.0),
        track_bounds.origin.y + track_bounds.size.height / 2.0,
    );
    visual.simulate_mouse_move(start, None, Modifiers::default());
    visual.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());

    // Move off the track vertically while staying inside member-menu.
    let inside_menu = point(
        px(track.origin_x + track.width * 0.75),
        menu_bounds.origin.y + px(8.0),
    );
    visual.simulate_mouse_move(inside_menu, Some(MouseButton::Left), Modifiers::default());
    let mid_vol = view.read_with(&*visual, |v, _| {
        v.voice_settings
            .prefs
            .user_volumes
            .get(&2)
            .copied()
            .unwrap_or(100)
    });
    assert!(
        mid_vol > 130 && mid_vol < 170,
        "expected ~150 while dragging inside member-menu off-track, got {mid_vol}"
    );

    // Move completely outside member-menu over overlay-backdrop toward max end.
    let outside_menu = point(px(track.origin_x + track.width + 60.0), px(12.0));
    visual.simulate_mouse_move(outside_menu, Some(MouseButton::Left), Modifiers::default());
    let max_vol = view.read_with(&*visual, |v, _| {
        v.voice_settings
            .prefs
            .user_volumes
            .get(&2)
            .copied()
            .unwrap_or(0)
    });
    assert_eq!(
        max_vol, 200,
        "dragging outside member-menu over overlay-backdrop must clamp to max 200"
    );

    // Releasing outside member-menu ends the drag cleanly without dismissing.
    visual.simulate_mouse_up(outside_menu, MouseButton::Left, Modifiers::default());
    draw(&mut visual);
    view.read_with(&*visual, |v, _| {
        assert!(v.slider_drag.is_none(), "mouse up must end slider_drag");
        assert!(
            v.member_menu.is_some(),
            "releasing a slider drag over backdrop must not dismiss member-menu"
        );
    });
}

/// 3) Opening PiP for a stream with audio keeps fullscreen entry reachable via
/// header button, settings panel button, and double-click, and pip-settings-panel
/// fits above the PiP footer controls without overlapping them.
#[cfg(feature = "voxhold-media")]
#[gpui::test]
async fn pip_with_audio_exposes_fullscreen_and_panel_clears_footer(cx: &mut TestAppContext) {
    let (mut visual, view, voice) = super::super::voice_tests::fixture(cx);
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.test_attach_detached_handle();
            panel.watch(audio_publication(7, "bob-screen", 2), window, cx);
        });
        view.update(app, |v, cx| {
            v.channel = 8;
            v.open_voice_room(8, window, cx);
        });
    });
    draw(&mut visual);

    assert!(
        visual.debug_bounds("pip-fullscreen").is_some(),
        "PiP header fullscreen button must be visible even with audio"
    );

    // Open PiP settings and verify no overlap with footer buttons.
    let pt = center_of(&mut visual, "pip-settings");
    click_at(&mut visual, pt);
    let panel_bounds = visual
        .debug_bounds("pip-settings-panel")
        .expect("pip-settings-panel must be painted");
    let settings_btn = visual
        .debug_bounds("pip-settings")
        .expect("pip-settings must be painted");
    let close_btn = visual
        .debug_bounds("pip-close")
        .expect("pip-close must be painted");
    assert!(
        f32::from(panel_bounds.origin.y + panel_bounds.size.height)
            <= f32::from(settings_btn.origin.y) + 0.5,
        "pip-settings-panel must not overlap pip-settings footer button"
    );
    assert!(
        f32::from(panel_bounds.origin.y + panel_bounds.size.height)
            <= f32::from(close_btn.origin.y) + 0.5,
        "pip-settings-panel must not overlap pip-close footer button"
    );
    assert!(
        visual.debug_bounds("pip-settings-audio").is_some(),
        "audio toggle remains visible when stream has audio"
    );
    assert!(
        visual.debug_bounds("pip-settings-fullscreen").is_some(),
        "fullscreen button must also appear in pip-settings-panel when stream has audio"
    );

    // Enter fullscreen from pip-settings-fullscreen button.
    let pt = center_of(&mut visual, "pip-settings-fullscreen");
    click_at(&mut visual, pt);
    assert!(
        voice.read_with(&*visual, |panel, _| panel.player_fullscreen()),
        "pip-settings-fullscreen must enter fullscreen"
    );

    // Exit fullscreen, then enter via PiP header button.
    visual.update(|window, app| {
        voice.update(app, |panel, cx| panel.exit_fullscreen(window, cx));
    });
    draw(&mut visual);
    assert!(!voice.read_with(&*visual, |panel, _| panel.player_fullscreen()));

    let pt = center_of(&mut visual, "pip-fullscreen");
    click_at(&mut visual, pt);
    assert!(
        voice.read_with(&*visual, |panel, _| panel.player_fullscreen()),
        "pip-fullscreen header button must enter fullscreen"
    );

    // Exit fullscreen, then enter via double-click on pip-picture.
    visual.update(|window, app| {
        voice.update(app, |panel, cx| panel.exit_fullscreen(window, cx));
    });
    draw(&mut visual);
    let pic_pt = center_of(&mut visual, "pip-picture");
    visual.simulate_mouse_move(pic_pt, None, Modifiers::default());
    visual.simulate_event(gpui::MouseDownEvent {
        button: MouseButton::Left,
        position: pic_pt,
        click_count: 2,
        ..Default::default()
    });
    visual.simulate_event(gpui::MouseUpEvent {
        button: MouseButton::Left,
        position: pic_pt,
        click_count: 2,
        ..Default::default()
    });
    draw(&mut visual);
    assert!(
        voice.read_with(&*visual, |panel, _| panel.player_fullscreen()),
        "double-clicking pip-picture with audio must enter fullscreen"
    );
}

/// 4) overlay-backdrop and settings-backdrop occlude clicks to underlying
/// elements, and clicking outside server-picker dismisses show_servers.
#[gpui::test]
async fn backdrops_occlude_underlying_clicks_and_server_picker_dismisses(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let client = voxhold_api::Client::new("http://127.0.0.1:1").unwrap();
    let (window, view) = super::super::settings_tests::make_app(cx, client);
    let mut visual = VisualTestContext::from_window(window.into(), cx).into_mut();

    visual.update(|_, app| {
        view.update(app, |v, cx| {
            v.channels = vec![voxhold_api::Channel {
                id: 9,
                name: "general".into(),
                kind: "text".into(),
                position: 0,
                permissions: 1,
                access_restricted: false,
                e2ee_required: false,
                comments_enabled: false,
                can_publish: false,
                unread_count: 0,
            }];
            v.channel = 9;
            v.access_pending = false;
            cx.notify();
        });
    });
    draw(&mut visual);

    let icon_pt = center_of(&mut visual, "update-icon");

    // Show server-picker; clicking outside over update-icon must dismiss
    // show_servers via overlay-backdrop without opening update-panel.
    visual.update(|_, app| {
        view.update(app, |v, cx| {
            v.show_servers = true;
            cx.notify();
        });
    });
    draw(&mut visual);
    assert!(visual.debug_bounds("overlay-backdrop").is_some());
    assert!(visual.debug_bounds("server-picker").is_some());

    click_at(&mut visual, icon_pt);
    view.read_with(&*visual, |v, _| {
        assert!(!v.show_servers, "outside click dismisses server picker");
        assert!(
            !v.update.panel_open,
            "overlay-backdrop occludes clicks to underlying update-icon"
        );
    });

    // Open settings modal; settings-backdrop must occlude clicks to update-icon.
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            let focus = v.settings_entry_focus.clone();
            v.open_settings(SettingsKind::Personal, focus, window, cx);
        });
    });
    draw(&mut visual);
    assert!(visual.debug_bounds("settings-backdrop").is_some());

    click_at(&mut visual, icon_pt);
    view.read_with(&*visual, |v, _| {
        assert!(
            !v.update.panel_open,
            "settings-backdrop must occlude clicks to underlying update-icon"
        );
    });
}
