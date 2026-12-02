//! Audio-scope regressions of the screen picker: a fresh share is silent, a
//! whole-screen share excludes Voxhold, a window share carries its own process,
//! and the explicit whole-device choice stays distinct.

use super::voice_screen_tests::{draw, open_picker, open_picker_with, window};
use gpui::TestAppContext;
use voxhold_media::screen_capture::SourceKind;
use voxhold_media::system_audio::AudioScope;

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
                .contains("кроме процессов Voxhold"),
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
