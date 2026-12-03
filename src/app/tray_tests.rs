//! Tests for single-instance activation routing and quit gating in `tray`.

use super::{window_message_action, TrayAction};
use crate::app::Voxhold;
use gpui::{AppContext, Entity, TestAppContext, VisualTestContext};
use gpui_component::Root;

fn add_tray_test_window(cx: &mut TestAppContext) -> (gpui::WindowHandle<Root>, Entity<Voxhold>) {
    let dir = std::env::temp_dir().join(format!(
        "voxhold-tray-unit-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let slot: std::rc::Rc<std::cell::RefCell<Option<Entity<Voxhold>>>> = Default::default();
    let captured = slot.clone();
    let window = cx.add_window(move |window, cx| {
        let view = cx.new(|cx| {
            Voxhold::new_with_startup(
                window,
                cx,
                "",
                Some(dir.join("workspace-layout.json")),
                Some(dir.join("instance.json")),
                Some(dir.join("sessions.bin")),
                false,
            )
        });
        *captured.borrow_mut() = Some(view.clone());
        Root::new(view.into(), window, cx)
    });
    let view = slot.borrow().clone().expect("view");
    cx.run_until_parked();
    (window, view)
}

#[test]
fn activate_message_maps_to_tray_action_open() {
    let taskbar_msg = 0xC100;
    let activate_msg = 0xC200;

    assert_eq!(
        window_message_action(activate_msg, taskbar_msg, activate_msg),
        Some(TrayAction::Open)
    );
    assert_eq!(
        window_message_action(activate_msg, 0, activate_msg),
        Some(TrayAction::Open)
    );
    assert_eq!(
        window_message_action(taskbar_msg, taskbar_msg, activate_msg),
        Some(TrayAction::Restore)
    );
    // Unregistered messages (0) must never match `WM_NULL` (0).
    assert_eq!(window_message_action(0, 0, 0), None);
    assert_eq!(window_message_action(0, taskbar_msg, activate_msg), None);
    assert_eq!(
        window_message_action(0x0010, taskbar_msg, activate_msg),
        None
    );
}

#[gpui::test]
async fn quitting_prevents_show_main_window_from_restoring(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_component::init(cx));
    let (window, view) = add_tray_test_window(cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.update(|window, app| {
        view.update(app, |v, cx| {
            v.notification_tray.set_proc_available(true);
            v.notification_tray.set_test_add_result(true);
            v.notification_tray.register(1).unwrap();
            assert!(!v.should_close_window(window, cx));
            assert!(v.hidden_to_tray);
            assert!(!v.window_active);

            // A late activation message arriving mid-quit must not restore the
            // hidden window.
            v.quitting = true;
            v.show_main_window(window, cx);
            assert!(v.hidden_to_tray);
            assert!(!v.window_active);

            v.tray_action(TrayAction::Open, window, cx);
            assert!(v.hidden_to_tray);
            assert!(!v.window_active);

            // When not quitting, `TrayAction::Open` restores the window.
            v.quitting = false;
            v.tray_action(TrayAction::Open, window, cx);
            assert!(!v.hidden_to_tray);
        });
    });
}
