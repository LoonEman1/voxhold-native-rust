//! Device-list load path: migration must write the preference and forward the
//! canonical endpoint to the live voice panel, not only update the pure model.

use super::*;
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

#[gpui::test]
async fn a_failed_output_keeps_the_request_but_persists_the_default(cx: &mut TestAppContext) {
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
                Some(None),
                "the applied slot is the default, not the failed request"
            );
            let epoch = v.voice_settings.meter_epoch;
            let session = v.session_generation;
            assert!(v.voice_meter_tick(epoch, session, cx));
            assert_eq!(
                v.voice_settings.prefs.output, "",
                "persistence follows the applied default, not the request"
            );
        });
    });
}
