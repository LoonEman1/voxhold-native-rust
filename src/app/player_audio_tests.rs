//! GPUI and unit regressions for Stage 4e viewer stream audio controls,
//! persistence, Escape ordering, and `StreamAudioMode` handling.

use super::*;
use crate::voice_room::{CallPhase, Rect};
use gpui::{
    div, point, px, size, Context, Entity, FocusHandle, Modifiers, MouseButton, Render,
    TestAppContext, VisualTestContext, Window,
};
use gpui_component::Root;
use std::path::PathBuf;
use voxhold_media::controller::{Participant, Publication};
use voxhold_media::runtime::VoiceUpdate;
use voxhold_media::viewer_audio::{StreamAudioConfig, ViewerAudioMode};

struct TestPlayerHost {
    voice: Entity<VoicePanel>,
    room_painted: bool,
    focus: FocusHandle,
}

impl TestPlayerHost {
    fn new(voice: Entity<VoicePanel>, cx: &mut Context<Self>) -> Self {
        Self {
            voice,
            room_painted: true,
            focus: cx.focus_handle(),
        }
    }
}

impl Render for TestPlayerHost {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let vw: f32 = viewport.width.into();
        let vh: f32 = viewport.height.into();
        let scale = window.scale_factor();
        let area = Rect::new(0.0, 0.0, vw.max(800.0), vh.max(600.0));
        let room_painted = self.room_painted;
        let (fullscreen, overlay) = self.voice.update(cx, |panel, cx| {
            panel.set_room_painted(room_painted);
            panel.set_dock_visible(false);
            panel.set_room_size(area.w, area.h);
            panel.set_player_layout(area, scale);
            let fullscreen = panel.player_fullscreen();
            let overlay = if fullscreen {
                panel.fullscreen_player_overlay(area, scale, window, cx)
            } else {
                panel.player_overlay(window, cx)
            };
            (fullscreen, overlay)
        });

        let mut root = div()
            .relative()
            .size_full()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|host, event: &gpui::KeyDownEvent, window, cx| {
                let key = event.keystroke.key.to_lowercase();
                if key == "escape" {
                    let handled = host.voice.update(cx, |panel, cx| {
                        panel.player_escape(window) || panel.pip_escape(window, cx)
                    });
                    if handled {
                        cx.stop_propagation();
                    }
                    return;
                }
                if key == "tab" {
                    let shift = event.keystroke.modifiers.shift;
                    host.voice.update(cx, |panel, cx| {
                        panel.cycle_focus(shift, window, cx);
                    });
                    cx.stop_propagation();
                    return;
                }
                if host
                    .voice
                    .update(cx, |panel, cx| panel.pip_key_down(&key, window, cx))
                {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_move(cx.listener(|host, event: &gpui::MouseMoveEvent, _, cx| {
                let pressed = event.pressed_button == Some(MouseButton::Left);
                let x: f32 = event.position.x.into();
                host.voice.update(cx, |panel, cx| {
                    panel.stream_audio_pointer_moved(x, pressed, cx);
                });
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|host, _, _, cx| {
                    host.voice.update(cx, |panel, cx| {
                        panel.stream_audio_pointer_up(cx);
                    });
                }),
            );
        if !fullscreen && room_painted {
            root = root.child(self.voice.clone());
        }
        if let Some(overlay) = overlay {
            root = root.child(overlay);
        }
        root
    }
}

fn test_client() -> voxhold_api::Client {
    let mut client = voxhold_api::Client::new("http://127.0.0.1:1").unwrap();
    client.set_token("token".into());
    client
}

fn participant(connection: &str, user_id: i64) -> Participant {
    Participant {
        connection_id: connection.into(),
        user_id,
        server_id: 1,
        channel_id: 7,
        self_mute: false,
        self_deaf: false,
        server_mute: false,
        reconnecting: false,
    }
}

fn publication(has_audio: bool, publisher: &str, user_id: i64) -> Publication {
    Publication {
        server_id: 1,
        channel_id: 7,
        publisher_user_id: user_id,
        publisher_connection_id: publisher.into(),
        mode: "server".into(),
        codec: "vp8".into(),
        has_audio,
        viewer_count: 1,
        started_at_ms: 1,
    }
}

fn draw(visual: &mut VisualTestContext) {
    visual.update(|window, app| {
        window.refresh();
        window.draw(app).clear();
    });
    visual.run_until_parked();
}

fn click_selector(visual: &mut VisualTestContext, id: &'static str) {
    let bounds = visual
        .debug_bounds(id)
        .unwrap_or_else(|| panic!("{id} must be painted"));
    let center = point(
        bounds.origin.x + bounds.size.width / 2.0,
        bounds.origin.y + bounds.size.height / 2.0,
    );
    visual.simulate_mouse_move(center, None, Modifiers::default());
    visual.simulate_click(center, Modifiers::default());
    draw(visual);
}

fn fixture(
    cx: &mut TestAppContext,
) -> (
    &'static mut VisualTestContext,
    Entity<TestPlayerHost>,
    Entity<VoicePanel>,
) {
    cx.update(|cx| gpui_component::init(cx));
    let voice_slot: Rc<Cell<Option<Entity<VoicePanel>>>> = Rc::new(Cell::new(None));
    let host_slot: Rc<Cell<Option<Entity<TestPlayerHost>>>> = Rc::new(Cell::new(None));
    let voice_out = voice_slot.clone();
    let host_out = host_slot.clone();
    let window = cx.add_window(move |window, cx| {
        let voice = cx.new(|cx| VoicePanel::new(test_client(), 1, 7, false, window, cx));
        voice.update(cx, |panel, _| {
            let mut rooms = std::collections::HashMap::new();
            rooms.insert(
                7,
                RoomAccess {
                    name: "Room A".into(),
                    readable: true,
                    e2ee: false,
                },
            );
            panel.set_rooms(rooms);
            panel.set_self_user(1);
            panel.set_room_state(7, Vec::new(), Vec::new());
            panel.test_set_call(
                7,
                CallPhase::Connected,
                vec![participant("alice", 1), participant("bob", 2)],
                vec!["alice".into()],
            );
            panel.test_attach_detached_handle();
        });
        voice_slot.set(Some(voice.clone()));
        let host = cx.new(|cx| TestPlayerHost::new(voice, cx));
        host_slot.set(Some(host.clone()));
        Root::new(host.into(), window, cx)
    });
    let mut visual = VisualTestContext::from_window(window.into(), cx).into_mut();
    visual.simulate_resize(size(px(1100.0), px(760.0)));
    draw(&mut visual);
    let voice = visual.update(|_, _| voice_out.take().unwrap());
    let host = visual.update(|_, _| host_out.take().unwrap());
    (visual, host, voice)
}

fn temp_layout_dir() -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "voxhold-player-audio-test-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let layout = dir.join("workspace-layout.json");
    (dir, layout)
}

#[gpui::test]
async fn silent_stream_hides_audio_slider_from_layout_and_focus_ring(cx: &mut TestAppContext) {
    let (mut visual, _host, voice) = fixture(cx);
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.watch(publication(false, "bob-screen", 2), window, cx);
            panel.toggle_stream_audio_popover(cx);
        });
    });
    draw(&mut visual);

    assert!(visual.debug_bounds("stream-audio").is_none());
    assert!(visual.debug_bounds("stream-audio-badge").is_none());
    assert!(visual.debug_bounds("stream-audio-slider").is_none());
    assert!(visual.debug_bounds("stream-audio-allow-adm-100").is_none());
    let ring = voice.read_with(&*visual, |panel, _| panel.test_focus_ring_ids());
    assert!(
        !ring.iter().any(|id| id.starts_with("stream-audio")),
        "silent stream must keep audio controls out of focus ring: {ring:?}"
    );

    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.watch(publication(true, "bob-audio", 2), window, cx);
        });
    });
    draw(&mut visual);
    assert!(visual.debug_bounds("stream-audio").is_some());
    assert!(visual.debug_bounds("stream-audio-badge").is_some());
    click_selector(&mut visual, "stream-audio-badge");
    assert!(visual.debug_bounds("stream-audio-slider").is_some());
    let ring = voice.read_with(&*visual, |panel, _| panel.test_focus_ring_ids());
    assert!(ring.contains(&"stream-audio"));
    assert!(ring.contains(&"stream-audio-badge"));
    assert!(ring.contains(&"stream-audio-slider"));
}

#[gpui::test]
async fn slider_drag_over_100_shows_boost_and_survives_watch_lifecycle(cx: &mut TestAppContext) {
    let (mut visual, _host, voice) = fixture(cx);
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.watch(publication(true, "bob-screen", 2), window, cx);
        });
    });
    draw(&mut visual);
    let _ = voice.update(&mut *visual, |panel, _| panel.test_take_stream_audio());

    click_selector(&mut visual, "stream-audio-badge");
    let bounds = voice
        .read_with(&*visual, |panel, _| panel.test_stream_audio_slider_bounds())
        .expect("slider bounds must be measured");
    let origin_x = f32::from(bounds.origin.x) + SLIDER_INSET;
    let width = (f32::from(bounds.size.width) - 2.0 * SLIDER_INSET).max(1.0);
    let y = f32::from(bounds.origin.y) + f32::from(bounds.size.height) / 2.0;

    let start = point(px(origin_x + width * 0.5), px(y));
    let target = point(px(origin_x + width * 0.75), px(y));
    visual.simulate_mouse_move(start, None, Modifiers::default());
    visual.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    draw(&mut visual);
    visual.simulate_mouse_move(target, Some(MouseButton::Left), Modifiers::default());
    draw(&mut visual);
    visual.simulate_mouse_up(target, MouseButton::Left, Modifiers::default());
    draw(&mut visual);

    let (percent, muted, allow_adm, _, popover_open) =
        voice.read_with(&*visual, |panel, _| panel.test_stream_audio_state());
    assert!(
        (149..=151).contains(&percent),
        "expected ~150% after 75% track drag, got {percent}"
    );
    assert!(!muted);
    assert!(!allow_adm);
    assert!(popover_open);
    assert!(
        visual.debug_bounds("stream-audio-boost").is_some(),
        "boost badge must appear above 100%"
    );
    let (_, sent_cfg) = voice
        .update(&mut *visual, |panel, _| panel.test_take_stream_audio())
        .expect("slider drag must push StreamAudioConfig to VoiceHandle");
    assert_eq!(sent_cfg, StreamAudioConfig::clamped(percent, false));

    // Close and re-watch: percent and muted persist, session flags reset, and
    // watch immediately sends the saved config to VoiceHandle.
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.allow_stream_adm_100(cx);
            panel.close_player(window);
            let (p_closed, m_closed, adm_closed, mode_closed, pop_closed) =
                panel.test_stream_audio_state();
            assert_eq!(p_closed, percent);
            assert_eq!(m_closed, muted);
            assert!(!adm_closed);
            assert_eq!(mode_closed, ViewerAudioMode::Software);
            assert!(!pop_closed);

            panel.watch(publication(true, "carol-screen", 3), window, cx);
        });
    });
    draw(&mut visual);
    let (next_selection, initial_cfg) = voice
        .update(&mut *visual, |panel, _| {
            (
                panel.test_watching_selection(),
                panel.test_take_stream_audio(),
            )
        });
    assert_eq!(
        initial_cfg,
        Some((
            next_selection.unwrap(),
            StreamAudioConfig::clamped(percent, false)
        ))
    );
}

#[gpui::test]
async fn save_viewer_audio_preserves_publish_preferences_independently(cx: &mut TestAppContext) {
    let (dir, layout) = temp_layout_dir();
    let prefs_path = dir.join("workspace-layout.json.stream.json");
    let seed = serde_json::json!({
        "quality": {
            "resolution": "P1440",
            "fps": 120,
            "bitrate_kbps": 10000,
            "audio_bitrate_kbps": 192
        },
        "codec": "vp9",
        "audio_enabled": true,
        "audio_scope": "WindowApplication"
    });
    std::fs::write(&prefs_path, serde_json::to_vec_pretty(&seed).unwrap()).unwrap();

    StreamPrefsStore::save_viewer_audio_file(&prefs_path, 175, true).unwrap();
    assert_eq!(StreamPrefsStore::load_viewer_audio_file(&prefs_path), (175, true));

    let raw = std::fs::read_to_string(&prefs_path).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed["codec"], "vp9");
    assert_eq!(parsed["audio_enabled"], true);
    assert_eq!(parsed["audio_scope"], "WindowApplication");
    assert_eq!(parsed["quality"]["fps"], 120);
    assert_eq!(parsed["viewer_audio"]["percent"], 175);
    assert_eq!(parsed["viewer_audio"]["muted"], true);

    let (mut visual, _host, voice) = fixture(cx);
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.set_stream_preferences(StreamPrefsStore::with_layout(Some(&layout)));
            let (percent, muted, _, _, _) = panel.test_stream_audio_state();
            assert_eq!((percent, muted), (175, true));
            panel.watch(publication(true, "bob-screen", 2), window, cx);
            let (_, cfg) = panel.test_take_stream_audio().unwrap();
            assert_eq!(cfg, StreamAudioConfig::clamped(175, true));
        });
    });

    let _ = std::fs::remove_file(&prefs_path);
    let _ = std::fs::remove_dir(&dir);
}

#[gpui::test]
async fn escape_closes_popover_before_exiting_fullscreen(cx: &mut TestAppContext) {
    let (mut visual, _host, voice) = fixture(cx);
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.watch(publication(true, "bob-screen", 2), window, cx);
            panel.player_toggle_fullscreen(window);
        });
    });
    draw(&mut visual);
    assert!(voice.read_with(&*visual, |panel, _| panel.player_fullscreen()));

    click_selector(&mut visual, "stream-audio-badge");
    assert!(voice.read_with(&*visual, |panel, _| panel.test_stream_audio_state().4));
    assert!(visual.debug_bounds("stream-audio-popover").is_some());

    visual.simulate_keystrokes("escape");
    draw(&mut visual);
    voice.read_with(&*visual, |panel, _| {
        assert!(
            !panel.test_stream_audio_state().4,
            "first Escape must close the volume popover"
        );
        assert!(
            panel.player_fullscreen(),
            "first Escape must NOT exit fullscreen while popover was open"
        );
    });

    visual.simulate_keystrokes("escape");
    draw(&mut visual);
    assert!(
        !voice.read_with(&*visual, |panel, _| panel.player_fullscreen()),
        "second Escape exits fullscreen"
    );
}

#[gpui::test]
async fn muted_on_failure_shows_allow_adm_button_and_respects_stale_guard(
    cx: &mut TestAppContext,
) {
    let (mut visual, host, voice) = fixture(cx);
    let selection = visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.watch(publication(true, "bob-screen", 2), window, cx);
            panel.test_watching_selection().unwrap()
        })
    });
    draw(&mut visual);
    let _ = voice.update(&mut *visual, |panel, _| panel.test_take_stream_audio());

    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            assert!(panel.test_apply_update(
                VoiceUpdate::StreamAudioMode {
                    selection,
                    attempt: 2,
                    revision: 4,
                    mode: ViewerAudioMode::MutedOnFailure,
                },
                window,
                cx,
            ));
            // Older attempt and older revision on current attempt must be ignored.
            assert!(!panel.test_apply_update(
                VoiceUpdate::StreamAudioMode {
                    selection,
                    attempt: 1,
                    revision: 99,
                    mode: ViewerAudioMode::Software,
                },
                window,
                cx,
            ));
            assert!(!panel.test_apply_update(
                VoiceUpdate::StreamAudioMode {
                    selection,
                    attempt: 2,
                    revision: 3,
                    mode: ViewerAudioMode::Software,
                },
                window,
                cx,
            ));
            // Wrong selection must be ignored.
            assert!(!panel.test_apply_update(
                VoiceUpdate::StreamAudioMode {
                    selection: selection + 99,
                    attempt: 3,
                    revision: 0,
                    mode: ViewerAudioMode::Software,
                },
                window,
                cx,
            ));
        });
    });
    draw(&mut visual);

    assert_eq!(
        voice.read_with(&*visual, |panel, _| panel.test_stream_audio_state().3),
        ViewerAudioMode::MutedOnFailure
    );
    assert!(visual.debug_bounds("stream-audio-allow-adm-100").is_some());

    click_selector(&mut visual, "stream-audio-allow-adm-100");
    let (_, _, allow_adm, _, _) =
        voice.read_with(&*visual, |panel, _| panel.test_stream_audio_state());
    assert!(allow_adm);
    let (_, sent) = voice
        .update(&mut *visual, |panel, _| panel.test_take_stream_audio())
        .expect("allow_adm_100 click must push updated StreamAudioConfig");
    assert!(sent.allow_adm_100);

    // Also verify PiP settings panel renders slider only when has_audio is true.
    visual.update(|_, app| {
        host.update(app, |h, cx| {
            h.room_painted = false;
            cx.notify();
        });
    });
    draw(&mut visual);
    click_selector(&mut visual, "pip-settings");
    assert!(visual.debug_bounds("pip-settings-panel").is_some());
    assert!(visual.debug_bounds("stream-audio-slider").is_some());
}
