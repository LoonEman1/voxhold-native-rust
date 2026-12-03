//! Device-list load path: migration must write the preference and forward the
//! canonical endpoint to the live voice panel, not only update the pure model.

use super::*;
use crate::voice_settings::Device;
use gpui::TestAppContext;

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
