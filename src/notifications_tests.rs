use super::*;

fn message(id: i64, author: &str) -> serde_json::Value {
    serde_json::json!({
        "channel_name": "qa-chat",
        "server_name": "QA",
        "message": {"id": id, "content": "hello", "author": {"username": author}}
    })
}

#[test]
fn disabled_or_active_window_produces_nothing() {
    let mut center = NotificationCenter::default();
    assert!(center
        .offer("notification.message", &message(1, "neva"), "owner", false)
        .is_none());
    center.enabled = true;
    assert!(center
        .offer("notification.message", &message(1, "neva"), "owner", true)
        .is_none());
    assert!(center
        .offer("notification.message", &message(1, "neva"), "owner", false)
        .is_some());
}

#[test]
fn a_failed_show_is_retried_and_a_successful_one_is_deduplicated() {
    let mut center = NotificationCenter::default();
    center.enabled = true;
    let (key, _, body) = center
        .offer("notification.message", &message(2, "neva"), "owner", false)
        .unwrap();
    assert_eq!(body, "neva: hello");
    // Native show failed: the key stays unseen.
    assert!(center
        .offer("notification.message", &message(2, "neva"), "owner", false)
        .is_some());
    center.shown(&key);
    assert!(center
        .offer("notification.message", &message(2, "neva"), "owner", false)
        .is_none());
    assert_eq!(center.shown, 1);
}

#[test]
fn own_messages_are_ignored() {
    let mut center = NotificationCenter::default();
    center.enabled = true;
    assert!(center
        .offer("notification.message", &message(3, "owner"), "owner", false)
        .is_none());
}

#[test]
fn enable_is_persisted_and_disable_clears_remembered_keys() {
    let dir = std::env::temp_dir().join(format!(
        "voxhold-notifications-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let path = path_from_layout(&dir.join("workspace-layout.json"));
    let mut center = NotificationCenter::with_path(Some(path.clone()));
    assert!(!center.enabled);
    assert!(center.set_enabled(true));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "true");
    center.shown("channel:1");
    assert!(center.set_enabled(false));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "false");
    assert!(center
        .offer("notification.message", &message(4, "neva"), "owner", false)
        .is_none());
    assert!(center.set_enabled(true));
    assert!(center
        .offer("notification.message", &message(4, "neva"), "owner", false)
        .is_some());
    std::fs::remove_dir_all(dir).ok();
}

#[cfg(windows)]
#[test]
fn tray_registration_is_idempotent_and_removal_is_safe() {
    let mut tray = TrayIcon::default();
    tray.test_add_result = Some(true);
    assert!(tray.register(1).is_ok());
    assert!(tray.register(1).is_ok());
    assert_eq!(tray.test_add_calls, 1);
    assert_eq!(tray.test_version_calls(), 1);
    assert_eq!(tray.test_icon_loads(), 1);
    assert!(tray.is_registered());
    tray.unregister(1);
    assert!(!tray.is_registered());
    assert_eq!(tray.test_delete_calls(), 1);
    // NIM_DELETE of a missing icon is not attempted again.
    tray.unregister(1);
    assert_eq!(tray.test_add_calls, 1);
    assert_eq!(tray.test_delete_calls(), 1);
}

#[cfg(windows)]
#[test]
fn restore_reuses_the_loaded_icon_and_reapplies_version_four() {
    let mut tray = TrayIcon::default();
    tray.test_add_result = Some(true);
    tray.register(1).unwrap();
    tray.restore(1).unwrap();
    tray.restore(1).unwrap();
    assert_eq!(tray.test_add_calls, 3);
    assert_eq!(tray.test_icon_loads(), 1);
    assert_eq!(tray.test_version_calls(), 3);
}

#[cfg(windows)]
#[test]
fn a_balloon_uses_the_test_seam_without_the_shell() {
    let mut tray = TrayIcon::default();
    tray.set_proc_available(true);
    tray.register(1).unwrap();
    assert!(tray.notification(1, "title", "body").is_ok());
    assert_eq!(tray.test_balloon_calls, 1);
}

#[cfg(windows)]
#[test]
fn a_balloon_does_not_register_without_a_live_window_proc() {
    let mut tray = TrayIcon::default();
    tray.set_test_add_result(true);
    assert!(tray.notification(1, "title", "body").is_err());
    assert_eq!(tray.test_add_calls, 0);
    assert!(!tray.is_registered());

    tray.set_proc_available(true);
    assert!(tray.notification(1, "title", "body").is_ok());
    assert_eq!(tray.test_add_calls, 1);
    assert_eq!(tray.test_balloon_calls, 1);
}

#[cfg(windows)]
#[test]
fn a_registration_is_bound_to_its_hwnd() {
    let mut tray = TrayIcon::default();
    tray.set_test_add_result(true);
    tray.set_proc_available(true);
    tray.register(1).unwrap();
    assert!(tray.is_available_for(1));
    assert!(!tray.is_available_for(2));

    // A second window replaces the entry: the old callback slot is dead.
    tray.register(2).unwrap();
    assert_eq!(tray.test_add_calls(), 2);
    assert_eq!(tray.test_delete_calls(), 1);
    assert!(tray.is_available_for(2));
    assert!(!tray.is_available_for(1));
    // The same window stays idempotent.
    assert!(tray.register(2).is_ok());
    assert_eq!(tray.test_add_calls(), 2);

    // An invalidation for the old HWND must not erase the new entry.
    tray.invalidate(1);
    assert!(tray.is_available_for(2));
}

#[cfg(windows)]
#[test]
fn a_destroyed_window_cannot_hide_or_show_a_balloon() {
    let mut tray = TrayIcon::default();
    tray.set_test_add_result(true);
    tray.set_proc_available(true);
    tray.register(1).unwrap();

    tray.invalidate(1);
    assert!(!tray.is_registered());
    assert!(!tray.is_available());
    assert!(!tray.is_available_for(1));
    let adds = tray.test_add_calls();
    assert!(tray.notification(1, "title", "body").is_err());
    assert_eq!(tray.test_add_calls(), adds);
    assert_eq!(tray.test_balloon_calls(), 0);
}

#[cfg(windows)]
#[test]
fn a_registered_icon_without_a_live_proc_is_not_available() {
    let mut tray = TrayIcon::default();
    tray.set_test_add_result(true);
    tray.set_proc_available(true);
    tray.register(1).unwrap();
    tray.set_proc_available(false);
    assert!(tray.is_registered());
    assert!(!tray.is_available());
    let adds = tray.test_add_calls();
    assert!(tray.notification(1, "title", "body").is_err());
    assert_eq!(tray.test_add_calls(), adds);
    assert_eq!(tray.test_balloon_calls(), 0);
}

#[cfg(windows)]
#[test]
fn a_late_balloon_does_not_resurrect_a_finished_tray() {
    let mut tray = TrayIcon::default();
    tray.set_test_add_result(true);
    tray.set_proc_available(true);
    tray.register(1).unwrap();
    tray.shut_down(1);
    assert!(!tray.is_registered());
    assert_eq!(tray.test_delete_calls(), 1);

    let adds = tray.test_add_calls();
    assert!(tray.notification(1, "title", "body").is_err());
    assert!(tray.register(1).is_err());
    assert!(tray.restore(1).is_err());
    assert_eq!(tray.test_add_calls(), adds);
    assert_eq!(tray.test_balloon_calls(), 0);
}

#[cfg(windows)]
#[test]
fn a_failed_restore_leaves_the_icon_unregistered() {
    let mut tray = TrayIcon::default();
    tray.test_add_result = Some(true);
    assert!(tray.register(1).is_ok());
    tray.test_add_result = Some(false);
    assert!(tray.restore(1).is_err());
    assert!(!tray.is_registered());
}

#[cfg(windows)]
#[test]
fn disabling_notifications_does_not_remove_the_icon() {
    let dir = std::env::temp_dir().join(format!(
        "voxhold-notification-tray-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut tray = TrayIcon::default();
    tray.test_add_result = Some(true);
    tray.register(1).unwrap();
    let mut center =
        NotificationCenter::with_path(Some(dir.join("workspace-layout.json.notifications.json")));
    assert!(center.set_enabled(true));
    assert!(center.set_enabled(false));
    assert!(!center.enabled);
    assert!(tray.is_registered());
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn whitespace_collapses_like_go() {
    let mut center = NotificationCenter::default();
    center.enabled = true;
    let data = serde_json::json!({
        "channel_name": "c", "server_name": "s",
        "message": {"id": 5, "content": "a\n\n  b", "author": {"username": "n"}}
    });
    let (_, _, body) = center
        .offer("notification.message", &data, "owner", false)
        .unwrap();
    assert_eq!(body, "n: a b");
}
