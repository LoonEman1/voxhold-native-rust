//! Audio-scope regressions of the screen picker: a fresh share is silent, the
//! scope follows the selected source kind, a monitor excludes Voxhold, a window
//! captures its own process tree, and the ordinary picker never offers a
//! whole-device choice.

use super::voice_screen_tests::{draw, monitor, open_picker, open_picker_with, wait_for, window};
use gpui::TestAppContext;
use std::sync::Arc;
use voxhold_media::publisher::Resolution;
use voxhold_media::screen_capture::SourceKind;
use voxhold_media::system_audio::{AudioDeviceInfo, AudioScope};

#[gpui::test]
async fn the_painted_on_air_card_names_the_audio_scope_with_stats(cx: &mut TestAppContext) {
    use voxhold_media::publisher::engine::PublishStats;
    use voxhold_media::publisher::{Phase, Quality, Sharing};
    let (mut visual, _view, voice) = super::voice_tests::fixture(cx);
    let scope = "Только звук app.exe (PID 42)";
    visual.update(|_window, app| {
        voice.update(app, |panel, _| {
            panel.test_set_screen_sharing(Sharing {
                phase: Phase::Live,
                live: true,
                quality: Some(Quality::default()),
                has_audio: true,
                audio_scope: Some(scope.into()),
                stats: Some(PublishStats {
                    fps: 30.0,
                    dropped: 2,
                    width: 1920,
                    height: 1080,
                    sources: 1,
                    audio_active: true,
                    audio_kbps: 96.0,
                    audio_packets_sent: 120,
                    audio_dropped: 0,
                    ..Default::default()
                }),
                ..Sharing::default()
            });
        });
    });
    draw(&mut visual);
    let line = voice.read_with(&*visual, |panel, _| panel.test_screen_on_air_line());
    assert!(
        line.contains(scope),
        "the shared on-air line must carry the real scope with stats: {line}"
    );
    assert!(
        line.contains("96"),
        "the measured audio rate must stay in the line: {line}"
    );
    assert!(
        line.ends_with(scope),
        "the scope must be appended to the measured line: {line}"
    );
    assert!(
        visual.debug_bounds("screen-on-air-quality").is_some(),
        "the stable quality selector must still mark the painted line"
    );
    // The text box embeds the exact painted line in its selector, so this
    // proves the scope reached the card and not only `sound_label`.
    let selector: &'static str = Box::leak(format!("screen-on-air-line:{line}").into_boxed_str());
    assert!(
        visual.debug_bounds(selector).is_some(),
        "the painted card must contain the exact on-air line: {line}"
    );
}

#[gpui::test]
async fn the_monitor_scope_is_fixed_and_audio_is_off_by_default(cx: &mut TestAppContext) {
    let (mut visual, _view, voice) = super::voice_tests::fixture(cx);
    draw(&mut visual);
    open_picker(&mut visual, &voice);
    voice.read_with(&*visual, |panel, _| {
        assert!(
            !panel.test_screen_request().audio,
            "a fresh monitor share must not publish the endpoint silently"
        );
        assert_eq!(panel.test_audio_toggle_label(), "Выключен");
        assert!(
            !panel.test_audio_scope_enabled(),
            "the fixed scope label is inert while audio is off"
        );
        assert_eq!(panel.test_audio_scope(), AudioScope::EverythingExceptSelf);
        assert!(
            panel
                .test_audio_scope_sentence()
                .contains("исходные звуковые сессии приложений")
                && panel
                    .test_audio_scope_sentence()
                    .contains("FxSound/Voicemeeter"),
            "{}",
            panel.test_audio_scope_sentence()
        );
    });
    visual.update(|_window, app| {
        voice.update(app, |panel, cx| {
            panel.test_toggle_system_audio(cx);
            assert!(panel.test_audio_scope_enabled());
            let request = panel.test_screen_request();
            assert!(request.audio);
            assert_eq!(
                request.audio_scope,
                AudioScope::EverythingExceptSelf,
                "a whole-screen share excludes Voxhold and never widens to Device"
            );
        });
    });
}

#[gpui::test]
async fn the_window_scope_is_fixed_and_a_kind_switch_recalculates_it(cx: &mut TestAppContext) {
    let (mut visual, _view, voice) = super::voice_tests::fixture(cx);
    draw(&mut visual);
    open_picker_with(
        &mut visual,
        &voice,
        SourceKind::Window,
        vec![window(9, "Браузер")],
    );
    visual.update(|win, app| {
        voice.update(app, |panel, cx| {
            panel.test_select_screen_source(window(9, "Браузер"), cx);
            panel.test_toggle_system_audio(cx);
            assert_eq!(
                panel.test_audio_scope(),
                AudioScope::WindowApplication,
                "a window captures its own process tree"
            );
            assert_eq!(
                panel.test_screen_request().audio_scope,
                AudioScope::WindowApplication,
                "the request carries the window scope"
            );
            assert!(
                panel.test_audio_scope_sentence().contains("окна"),
                "{}",
                panel.test_audio_scope_sentence()
            );

            // Switching to a monitor keeps audio enabled but recalculates the
            // scope instead of carrying the window choice across.
            panel.test_switch_share_kind(SourceKind::Monitor, win, cx);
            assert_eq!(
                panel.test_audio_scope(),
                AudioScope::EverythingExceptSelf,
                "the monitor always uses the excluding endpoint scope"
            );
            assert_eq!(
                panel.test_screen_request().audio_scope,
                AudioScope::EverythingExceptSelf
            );
        });
    });
}

#[gpui::test]
async fn the_picker_does_not_offer_a_whole_device_scope(cx: &mut TestAppContext) {
    let (mut visual, _view, voice) = super::voice_tests::fixture(cx);
    draw(&mut visual);
    open_picker(&mut visual, &voice);
    visual.update(|_window, app| {
        voice.update(app, |panel, cx| {
            panel.test_toggle_system_audio(cx);
        });
    });
    draw(&mut visual);
    assert!(
        visual
            .debug_bounds("share-option-Всё устройство вывода")
            .is_none(),
        "the ordinary picker must not offer a scope that includes the room"
    );
}

type QueuedScreenRequest = (
    &'static str,
    u64,
    Option<voxhold_media::publisher::PublishRequest>,
);

fn legacy_layout() -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("voxhold-audio-scope-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let layout = dir.join("layout.json");
    std::fs::write(
        dir.join("layout.json.stream.json"),
        br#"{"audio_enabled":true,"audio_scope":"Device"}"#,
    )
    .unwrap();
    (dir, layout)
}

fn default_device() -> AudioDeviceInfo {
    AudioDeviceInfo {
        id: "test".into(),
        label: "Устройство вывода по умолчанию".into(),
        format: "48000 Гц · 2 канала · 16 бит PCM".into(),
    }
}

fn published_request(
    requests: &[QueuedScreenRequest],
) -> &voxhold_media::publisher::PublishRequest {
    let mut publishes = requests.iter().filter(|(kind, _, _)| *kind == "publish");
    let (_, _, request) = publishes
        .next()
        .expect("a normal Start queues exactly one publish");
    assert!(
        publishes.next().is_none(),
        "one Start must not queue a second publish"
    );
    request.as_ref().expect("the publish carries a request")
}

fn cleanup_legacy_layout(dir: std::path::PathBuf) {
    let _ = std::fs::remove_dir_all(dir);
}

/// A legacy file that still says `Device` must be normalized before the real
/// Start path builds its publish request; a monitor captures the endpoint
/// except this client.
#[gpui::test]
async fn a_legacy_device_preference_starts_a_monitor_with_the_kind_scope(cx: &mut TestAppContext) {
    use crate::voice_panel::StreamPrefsStore;

    let (mut visual, _view, voice) = super::voice_tests::fixture(cx);
    draw(&mut visual);
    let (dir, layout) = legacy_layout();
    let source = monitor(3, "Экран", 1920, 1080);
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.test_attach_detached_handle();
            panel.set_stream_preferences(StreamPrefsStore::with_layout(Some(&layout)));
            panel.test_set_share_gate(Ok(()));
            panel.test_set_audio_probe(Arc::new(|| Ok(default_device())));
            panel.test_open_screen_share(window, cx);
            panel.test_select_screen_source(source.clone(), cx);
        });
    });
    wait_for(&mut visual, &voice, |panel| !panel.test_audio_pending());
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            assert!(panel.test_can_start());
            panel.test_start_screen_share(window, cx);
            let requests = panel.test_take_screen_requests();
            let request = published_request(&requests);
            assert_eq!(request.source, source, "the selected monitor is sent");
            assert_eq!(
                request.audio_scope,
                AudioScope::EverythingExceptSelf,
                "a monitor never widens the legacy Device value"
            );
            assert!(request.audio, "the legacy file enabled system audio");
            assert_eq!(request.quality.resolution, Resolution::P1080);
            assert_eq!(request.quality.fps, 30);
            assert_eq!(request.quality.bitrate_kbps, 6000);
            assert_eq!(request.quality.audio_bitrate_kbps, 128);
        });
    });
    cleanup_legacy_layout(dir);
}

/// The same legacy file opened on the window tab must start the window process
/// tree, not the endpoint scope the old file named.
#[gpui::test]
async fn a_legacy_device_preference_starts_a_window_with_the_kind_scope(cx: &mut TestAppContext) {
    use crate::voice_panel::StreamPrefsStore;

    let (mut visual, _view, voice) = super::voice_tests::fixture(cx);
    draw(&mut visual);
    let (dir, layout) = legacy_layout();
    let source = window(9, "Браузер");
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.test_attach_detached_handle();
            panel.set_stream_preferences(StreamPrefsStore::with_layout(Some(&layout)));
            panel.test_set_share_gate(Ok(()));
            panel.test_set_audio_probe(Arc::new(|| Ok(default_device())));
            panel.test_open_screen_share(window, cx);
            panel.test_switch_share_kind(SourceKind::Window, window, cx);
            panel.test_select_screen_source(source.clone(), cx);
        });
    });
    wait_for(&mut visual, &voice, |panel| !panel.test_audio_pending());
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            assert!(panel.test_can_start());
            panel.test_start_screen_share(window, cx);
            let requests = panel.test_take_screen_requests();
            let request = published_request(&requests);
            assert_eq!(request.source, source, "the selected window is sent");
            assert_eq!(
                request.audio_scope,
                AudioScope::WindowApplication,
                "a window captures its own process tree"
            );
            assert!(request.audio, "the legacy file enabled system audio");
            // The default 1080p preference is clamped to this 720p window.
            assert_eq!(request.quality.resolution, Resolution::P720);
            assert_eq!(request.quality.fps, 30);
            assert_eq!(request.quality.bitrate_kbps, 6000);
            assert_eq!(request.quality.audio_bitrate_kbps, 128);
        });
    });
    cleanup_legacy_layout(dir);
}
