//! Device-list load path: migration must write the preference and forward the
//! canonical endpoint to the live voice panel, not only update the pure model.

use super::*;
use crate::voice_room::CallPhase;
use crate::voice_settings::Device;
use gpui::TestAppContext;
use voxhold_media::runtime::VoiceUpdate;

fn output(id: &str, name: &str) -> Device {
    Device {
        id: id.into(),
        name: name.into(),
        input: false,
    }
}

#[gpui::test]
async fn device_load_migrates_output_and_selects_the_endpoint(cx: &mut TestAppContext) {
    let (mut visual, view, voice) = super::voice_tests::fixture(cx);
    visual.update(|_window, app| {
        view.update(app, |v, cx| {
            v.voice_settings.path = None;
            v.voice_settings.prefs.output = "3:USB DAC".into();
            v.apply_voice_devices(vec![output("spk-guid", "USB DAC")], cx);
            assert_eq!(
                v.voice_settings.prefs.output, "spk-guid",
                "the loaded legacy output is persisted as the endpoint id"
            );
            assert_eq!(
                voice.read(cx).test_controls().output.as_deref(),
                Some("spk-guid"),
                "the live panel receives the migrated selection"
            );
        });
    });
}

fn applied(value: Option<&str>) -> VoiceUpdate {
    VoiceUpdate::Output {
        applied: value.map(str::to_owned),
        audible: true,
        working: true,
        error: None,
    }
}

#[gpui::test]
async fn session_transitions_and_a_new_selection_clear_the_applied_output(cx: &mut TestAppContext) {
    let (mut visual, _view, voice) = super::voice_tests::fixture(cx);
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.test_apply_update(applied(Some("A")), window, cx);
            assert_eq!(panel.applied_output(), Some(Some("A".into())));
            panel.test_apply_update(VoiceUpdate::Connecting, window, cx);
            assert_eq!(panel.applied_output(), None);
            panel.test_apply_update(applied(Some("A")), window, cx);
            panel.test_apply_update(VoiceUpdate::Reconnecting, window, cx);
            assert_eq!(panel.applied_output(), None);
            panel.test_apply_update(applied(Some("A")), window, cx);
            panel.test_apply_update(VoiceUpdate::Ended(None), window, cx);
            assert_eq!(panel.applied_output(), None);
            panel.test_apply_update(applied(Some("A")), window, cx);
            panel.select_output(Some("B".into()));
            assert_eq!(
                panel.applied_output(),
                None,
                "a new request invalidates the old applied report"
            );
            assert_eq!(panel.test_controls().output.as_deref(), Some("B"));
        });
    });
}

#[gpui::test]
async fn a_new_call_does_not_persist_a_previous_applied_output(cx: &mut TestAppContext) {
    let (mut visual, view, voice) = super::voice_tests::fixture(cx);
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.active_settings = Some(SettingsKind::Personal);
            v.personal.as_mut().unwrap().dialog.active = 1;
            v.voice_settings.path = None;
            v.voice_settings.prefs.output = "A".into();
            cx.notify();
        });
        voice.update(app, |panel, cx| {
            panel.test_apply_update(applied(Some("A")), window, cx);
            panel.test_apply_update(VoiceUpdate::Ended(None), window, cx);
            panel.select_output(Some("B".into()));
            panel.test_set_call(7, CallPhase::Connected, Vec::new(), Vec::new());
        });
        view.update(app, |v, _| v.voice_settings.prefs.output = "B".into());
    });
    visual.update(|_window, app| {
        view.update(app, |v, cx| {
            let epoch = v.voice_settings.meter_epoch;
            let session = v.session_generation;
            assert!(v.voice_meter_tick(epoch, session, cx));
            assert_eq!(
                v.voice_settings.prefs.output, "B",
                "a new call must not persist the previous call's endpoint"
            );
        });
    });
}

#[gpui::test]
async fn a_failed_output_keeps_the_request_and_does_not_wipe_saved_preference(
    cx: &mut TestAppContext,
) {
    let (mut visual, view, voice) = super::voice_tests::fixture(cx);
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.active_settings = Some(SettingsKind::Personal);
            v.personal.as_mut().unwrap().dialog.active = 1;
            v.voice_settings.path = None;
            v.voice_settings.prefs.output = "req-guid".into();
            cx.notify();
        });
        voice.update(app, |panel, cx| {
            panel.select_output(Some("req-guid".into()));
            panel.test_apply_update(
                VoiceUpdate::Output {
                    applied: None,
                    audible: false,
                    working: false,
                    error: Some("failed".into()),
                },
                window,
                cx,
            );
        });
    });
    visual.update(|_window, app| {
        view.update(app, |v, cx| {
            assert_eq!(
                voice.read(cx).test_controls().output.as_deref(),
                Some("req-guid"),
                "the failed request stays available for a retry"
            );
            assert_eq!(
                voice.read(cx).applied_output(),
                None,
                "a total failure does not emit an applied default that overwrites prefs"
            );
            let epoch = v.voice_settings.meter_epoch;
            let session = v.session_generation;
            assert!(v.voice_meter_tick(epoch, session, cx));
            assert_eq!(
                v.voice_settings.prefs.output, "req-guid",
                "a transient playout failure must not wipe the saved output device"
            );
        });
    });
}
