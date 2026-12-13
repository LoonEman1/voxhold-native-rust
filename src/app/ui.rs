use gpui::{div, prelude::*, px, rgba, AnyElement};

pub(crate) fn ink(value: u32) -> gpui::Rgba {
    rgba((value << 8) | 0xff)
}

pub(crate) fn ink_alpha(value: u32, alpha: u8) -> gpui::Rgba {
    rgba((value << 8) | u32::from(alpha))
}

/// One icon from the shipped `assets/` directory. SVGs use `currentColor`, so
/// the caller controls the tint through `text_color`.
pub(crate) fn icon(resource: &'static str, size: f32, color: gpui::Rgba) -> AnyElement {
    gpui::svg()
        .path(resource)
        .w(px(size))
        .h(px(size))
        .text_color(color)
        .into_any_element()
}

/// A centered history divider: the line is masked by the label, matching Go's
/// date separator and the unread boundary.
pub(crate) fn history_divider(
    label: &str,
    accent: u32,
    line: u32,
    bg: u32,
    bold: bool,
) -> AnyElement {
    div()
        .relative()
        .w_full()
        .h(px(36.))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .absolute()
                .left(px(20.))
                .right(px(20.))
                .h(px(1.))
                .bg(ink(line)),
        )
        .child(
            div()
                .px(px(12.))
                .bg(ink(bg))
                .text_size(px(12.))
                .text_color(ink(accent))
                .when(bold, |text| text.font_weight(gpui::FontWeight::BOLD))
                .child(label.to_string()),
        )
        .into_any_element()
}

pub(crate) fn channel_icon(kind: &str, color: gpui::Rgba) -> AnyElement {
    let resource = match kind {
        "voice" => "icons/volume.svg",
        "news" => "icons/news.svg",
        _ => "icons/hash.svg",
    };
    icon(resource, 17., color)
}

pub(super) fn role_ink(color: u32, light: bool) -> u32 {
    if !light {
        return color;
    }
    match color {
        0xffc45d => 0x9a5b00,
        0xa993ff => 0x5c42b8,
        0x63d8e6 => 0x0b7285,
        _ => color,
    }
}

/// What a realtime event asks the controller to do next.
#[derive(Default)]
pub(super) struct RealtimeEffect {
    pub(super) resync: bool,
    pub(super) access: bool,
    pub(super) personal_channels: bool,
    pub(super) servers: bool,
    pub(super) server_removed: bool,
    /// Removed attachment ids whose thumbnails/viewer are released on UI.
    pub(super) attachments: Vec<String>,
    /// Bounded tombstone rollover restarts one history refresh after batch.
    pub(super) restart_history: bool,
    pub(super) recents: bool,
    pub(super) pins: bool,
    pub(super) conversation_reactions: Vec<(i64, i64)>,
    pub(super) recording_access: bool,
    pub(super) recording_event: bool,
    #[cfg_attr(not(feature = "voxhold-media"), allow(dead_code))]
    pub(super) voice_rooms: bool,
}

/// Text of the reconnect line in the existing chat status area. Kept apart
/// from rendering so the `None`/`Some` contract is testable without a window.
pub(super) fn reconnect_status_line(reconnecting: bool) -> Option<&'static str> {
    reconnecting.then_some("Переподключаемся…")
}

/// The tray adapter uses the same fake handle as `window_hwnd` in tests; the
/// GPUI test window has no platform HWND.
pub(super) fn notification_hwnd(window: &gpui::Window) -> isize {
    #[cfg(test)]
    {
        let _ = window;
        super::tray::TEST_WINDOW_HANDLE
    }
    #[cfg(not(test))]
    {
        super::personal_ops::hwnd(window)
    }
}

pub(super) fn avatar(
    image: Option<std::sync::Arc<gpui::RenderImage>>,
    name: &str,
    size: f32,
) -> AnyElement {
    let circle = div()
        .size(px(size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .overflow_hidden();
    if let Some(image) = image {
        circle.child(
            gpui::img(image)
                .size_full()
                .object_fit(gpui::ObjectFit::Cover),
        )
    } else {
        circle
            .bg(ink(crate::members::avatar_color(name)))
            .text_color(ink(0x151510))
            .text_size(px(if size >= 30. { 13. } else { 10. }))
            .font_weight(gpui::FontWeight::BOLD)
            .child(crate::members::initials(name))
    }
    .into_any_element()
}
