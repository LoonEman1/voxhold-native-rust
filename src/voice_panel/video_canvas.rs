//! Lightweight leaf GPUI views for high-frequency voice/video surfaces.
//!
//! Updating a leaf entity's `cx.notify()` repaints ONLY that leaf element
//! without triggering `VoicePanel::render` or `Voxhold::render` (which would
//! rebuild the server rail, channel list, chat message list and member panel).

use gpui::{div, img, prelude::*, px, rgb, Context, Render, RenderImage, Window};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

pub(crate) type SharedFrameSlot = Rc<RefCell<Option<Arc<RenderImage>>>>;

/// Leaf video surface that reads the latest `Arc<RenderImage>` from a shared
/// slot updated before `Window::drop_image`.
pub(crate) struct VideoCanvas {
    slot: SharedFrameSlot,
}

impl VideoCanvas {
    pub(crate) fn new(slot: SharedFrameSlot) -> Self {
        Self { slot }
    }
}

impl Render for VideoCanvas {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let image = self.slot.borrow().clone();
        div().size_full().when_some(image, |root, image| {
            root.child(
                img(image)
                    .w_full()
                    .h_full()
                    .object_fit(gpui::ObjectFit::Contain),
            )
        })
    }
}

/// Leaf microphone level bar updated at 20 Hz while the voice room is painted.
pub(crate) struct MicMeter {
    level: f32,
    muted: bool,
    track_bg: u32,
    fill_muted: u32,
    fill_active: u32,
}

impl MicMeter {
    pub(crate) fn new(track_bg: u32, fill_muted: u32, fill_active: u32) -> Self {
        Self {
            level: 0.0,
            muted: true,
            track_bg,
            fill_muted,
            fill_active,
        }
    }

    pub(crate) fn sync(
        &mut self,
        level: f32,
        muted: bool,
        track_bg: u32,
        fill_muted: u32,
        fill_active: u32,
    ) -> bool {
        let level = level.clamp(0.0, 1.0);
        let changed = (self.level - level).abs() > 0.01
            || self.muted != muted
            || self.track_bg != track_bg
            || self.fill_muted != fill_muted
            || self.fill_active != fill_active;
        self.level = level;
        self.muted = muted;
        self.track_bg = track_bg;
        self.fill_muted = fill_muted;
        self.fill_active = fill_active;
        changed
    }
}

impl Render for MicMeter {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let fill = if self.muted {
            self.fill_muted
        } else {
            self.fill_active
        };
        div()
            .w(px(90.))
            .h(px(5.))
            .rounded(px(3.))
            .bg(rgb(self.track_bg))
            .child(
                div()
                    .h(px(5.))
                    .w(px(90. * self.level))
                    .rounded(px(3.))
                    .bg(rgb(fill)),
            )
    }
}
