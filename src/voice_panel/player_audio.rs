//! Unified viewer stream audio state, 0-200% slider UI, and ADM fallback action.

use super::*;
use gpui::{Bounds, Pixels};
use std::cell::Cell;
use std::rc::Rc;
use voxhold_media::viewer_audio::{StreamAudioConfig, ViewerAudioMode, MAX_STREAM_VOLUME_PERCENT};

const SLIDER_INSET: f32 = 8.0;
const TRACK_HEIGHT: f32 = 4.0;
const HANDLE_RADIUS: f32 = 6.0;
const BOOST_ACCENT_DARK: u32 = 0xf59e0b;
const BOOST_ACCENT_LIGHT: u32 = 0xb45309;

/// Per-panel viewer stream audio state. `percent` and `muted` persist across
/// streams, while session-only flags reset on each `watch` or `close_player`.
#[derive(Clone, Debug)]
pub struct PlayerAudioState {
    pub percent: u16,
    pub muted: bool,
    pub allow_adm_100: bool,
    pub mode: ViewerAudioMode,
    pub popover_open: bool,
    pub dragging: bool,
    pub last_selection: u64,
    pub last_attempt: u64,
    pub last_revision: u64,
    pub slider_bounds: Option<Bounds<Pixels>>,
    slider_bounds_cell: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl Default for PlayerAudioState {
    fn default() -> Self {
        Self {
            percent: 100,
            muted: false,
            allow_adm_100: false,
            mode: ViewerAudioMode::Software,
            popover_open: false,
            dragging: false,
            last_selection: 0,
            last_attempt: 0,
            last_revision: 0,
            slider_bounds: None,
            slider_bounds_cell: Rc::new(Cell::new(None)),
        }
    }
}

impl PlayerAudioState {
    pub fn config(&self) -> StreamAudioConfig {
        StreamAudioConfig::clamped(self.percent, self.muted).with_allow_adm_100(self.allow_adm_100)
    }

    pub(super) fn reset_session(&mut self, selection: u64) {
        self.allow_adm_100 = false;
        self.mode = ViewerAudioMode::Software;
        self.popover_open = false;
        self.dragging = false;
        self.last_selection = selection;
        self.last_attempt = 0;
        self.last_revision = 0;
        self.slider_bounds = None;
        self.slider_bounds_cell.set(None);
    }
}

pub(super) fn stream_slider_percent(bounds: Bounds<Pixels>, x: f32) -> u16 {
    let origin_x = f32::from(bounds.origin.x) + SLIDER_INSET;
    let width = (f32::from(bounds.size.width) - 2.0 * SLIDER_INSET).max(1.0);
    let ratio = ((x - origin_x) / width).clamp(0.0, 1.0);
    (ratio * f32::from(MAX_STREAM_VOLUME_PERCENT))
        .round()
        .clamp(0.0, f32::from(MAX_STREAM_VOLUME_PERCENT)) as u16
}

impl VoicePanel {
    pub(super) fn begin_watch_audio(&mut self, selection: u64) {
        self.stream_audio.reset_session(selection);
        self.push_stream_audio_config();
    }

    pub(super) fn close_player_audio(&mut self) {
        self.stream_audio.reset_session(0);
    }

    #[cfg(test)]
    pub fn stream_muted(&self) -> bool {
        self.stream_audio.muted
    }

    pub fn stream_audio_dragging(&self) -> bool {
        self.stream_audio.dragging
    }

    pub(super) fn push_stream_audio_config(&self) {
        if let (Some(selection), Some(handle)) = (self.watching_selection, &self.handle) {
            handle.set_stream_audio_config(selection, self.stream_audio.config());
        }
    }

    pub fn set_stream_audio_percent(&mut self, percent: u16, cx: &mut Context<Self>) {
        let percent = percent.min(MAX_STREAM_VOLUME_PERCENT);
        if self.stream_audio.percent == percent {
            return;
        }
        self.stream_audio.percent = percent;
        self.push_stream_audio_config();
        self.remember_viewer_audio(cx);
        cx.notify();
    }

    pub fn toggle_stream_mute(&mut self, cx: &mut Context<Self>) {
        let Some(selection) = self.watching_selection else {
            return;
        };
        self.stream_audio.muted = !self.stream_audio.muted;
        if let Some(handle) = &self.handle {
            handle.set_stream_audio_config(selection, self.stream_audio.config());
            handle.stream_mute(selection, self.stream_audio.muted);
        }
        self.remember_viewer_audio(cx);
        cx.notify();
    }

    pub fn toggle_stream_audio_popover(&mut self, cx: &mut Context<Self>) {
        if !self.has_audio() {
            self.stream_audio.popover_open = false;
            self.stream_audio.dragging = false;
            return;
        }
        self.stream_audio.popover_open = !self.stream_audio.popover_open;
        if !self.stream_audio.popover_open {
            self.stream_audio.dragging = false;
        }
        cx.notify();
    }

    pub fn allow_stream_adm_100(&mut self, cx: &mut Context<Self>) {
        self.stream_audio.allow_adm_100 = true;
        self.push_stream_audio_config();
        cx.notify();
    }

    pub fn stream_audio_pointer_moved(
        &mut self,
        x: f32,
        pressed_left: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.stream_audio.dragging {
            return;
        }
        if !pressed_left {
            self.stream_audio.dragging = false;
            cx.notify();
            return;
        }
        let bounds = self
            .stream_audio
            .slider_bounds_cell
            .get()
            .or(self.stream_audio.slider_bounds);
        self.stream_audio.slider_bounds = bounds;
        if let Some(bounds) = bounds {
            let next = stream_slider_percent(bounds, x);
            self.set_stream_audio_percent(next, cx);
        }
    }

    pub fn stream_audio_pointer_up(&mut self, cx: &mut Context<Self>) {
        if self.stream_audio.dragging {
            self.stream_audio.dragging = false;
            cx.notify();
        }
    }

    pub(super) fn apply_stream_audio_mode(
        &mut self,
        selection: u64,
        attempt: u64,
        revision: u64,
        mode: ViewerAudioMode,
    ) -> bool {
        if self.watching_selection != Some(selection) {
            return false;
        }
        if self.stream_audio.last_selection == selection {
            if attempt < self.stream_audio.last_attempt {
                return false;
            }
            if attempt == self.stream_audio.last_attempt
                && revision < self.stream_audio.last_revision
            {
                return false;
            }
        }
        self.stream_audio.last_selection = selection;
        self.stream_audio.last_attempt = attempt;
        self.stream_audio.last_revision = revision;
        self.stream_audio.mode = mode;
        true
    }

    fn boost_color(&self, c: VoiceColors) -> u32 {
        if c.light {
            BOOST_ACCENT_LIGHT
        } else {
            BOOST_ACCENT_DARK
        }
    }

    /// Unified mute button, volume percentage badge, and optional popover /
    /// ADM-fallback controls for the floating and fullscreen stream players.
    pub(super) fn player_audio_controls(
        &mut self,
        area: Rect,
        origin: (f32, f32),
        fullscreen: bool,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        if !self.has_audio() {
            return Vec::new();
        }
        self.stream_audio.slider_bounds = self.stream_audio.slider_bounds_cell.get();
        let c = self.colors();
        let percent = self.stream_audio.percent;
        let muted = self.stream_audio.muted;
        let boosted = !muted && percent > 100;
        let badge_w = 50.0;
        let badge_h = if fullscreen { 30.0 } else { 24.0 };
        let badge_x = if fullscreen {
            area.x - origin.0 - badge_w - 6.0
        } else {
            area.x - origin.0 - badge_w - 4.0
        };
        let badge_y = area.y - origin.1 + (area.h - badge_h) / 2.0;

        let mute_btn = div()
            .id("stream-audio")
            .debug_selector(|| "stream-audio".into())
            .absolute()
            .left(px(area.x - origin.0))
            .top(px(area.y - origin.1))
            .w(px(area.w))
            .h(px(area.h))
            .rounded(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .track_focus(&self.player_actions[0])
            .child(
                div()
                    .id("stream-audio-mute")
                    .debug_selector(|| "stream-audio-mute".into())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(super::view::vector_icon(
                        if muted {
                            "icons/headphones-off.svg"
                        } else {
                            "icons/volume.svg"
                        },
                        16.,
                        rgb(if muted { c.danger } else { c.fg }),
                    )),
            )
            .on_click(cx.listener(|panel, _, _, cx| panel.toggle_stream_mute(cx)))
            .into_any_element();

        let badge_color = if muted {
            c.muted
        } else if boosted {
            self.boost_color(c)
        } else {
            c.fg
        };
        let badge_border = if boosted { self.boost_color(c) } else { c.line };
        let badge_btn = div()
            .id("stream-audio-badge")
            .debug_selector(|| "stream-audio-badge".into())
            .absolute()
            .left(px(badge_x))
            .top(px(badge_y))
            .w(px(badge_w))
            .h(px(badge_h))
            .rounded(px(7.))
            .bg(rgb(c.surface))
            .border_1()
            .border_color(rgb(badge_border))
            .text_color(rgb(badge_color))
            .text_size(px(11.))
            .font_weight(gpui::FontWeight::BOLD)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .track_focus(&self.player_actions[9])
            .child(format!("{percent}%"))
            .on_click(cx.listener(|panel, _, _, cx| panel.toggle_stream_audio_popover(cx)))
            .into_any_element();

        let mut elements = vec![badge_btn, mute_btn];
        if self.stream_audio.popover_open {
            elements.push(self.stream_audio_popover(area, origin, fullscreen, cx));
        } else if self.stream_audio.mode == ViewerAudioMode::MutedOnFailure {
            elements.push(self.adm_fallback_banner(area, origin, fullscreen, cx));
        }
        elements
    }

    fn stream_audio_popover(
        &mut self,
        area: Rect,
        origin: (f32, f32),
        fullscreen: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let c = self.colors();
        let pop_w = 216.0;
        let pop_x = if fullscreen {
            (area.x - origin.0 - 56.0).max(12.0)
        } else {
            (area.right() - origin.0 - pop_w).max(8.0)
        };
        let pop_bottom = if fullscreen { 64.0 } else { 42.0 };
        let mut pop = div()
            .id("stream-audio-popover")
            .debug_selector(|| "stream-audio-popover".into())
            .occlude()
            .absolute()
            .left(px(pop_x))
            .bottom(px(pop_bottom))
            .w(px(pop_w))
            .p(px(10.))
            .rounded(px(10.))
            .bg(rgb(c.surface))
            .border_1()
            .border_color(rgb(c.line))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap_2()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(cx.listener(|panel, event: &gpui::MouseMoveEvent, _, cx| {
                let pressed = event.pressed_button == Some(MouseButton::Left);
                panel.stream_audio_pointer_moved(event.position.x.into(), pressed, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|panel, _, _, cx| panel.stream_audio_pointer_up(cx)),
            )
            .child(self.stream_audio_slider(false, cx));
        if self.stream_audio.muted {
            pop = pop.child(
                div()
                    .text_size(px(11.))
                    .text_color(rgb(c.muted))
                    .child("Звук трансляции выключен"),
            );
        }
        if self.stream_audio.mode == ViewerAudioMode::MutedOnFailure {
            pop = pop.child(self.adm_fallback_button(cx));
        }
        pop.into_any_element()
    }

    fn adm_fallback_banner(
        &self,
        area: Rect,
        origin: (f32, f32),
        fullscreen: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let c = self.colors();
        let banner_w = 200.0;
        let banner_x = if fullscreen {
            (area.x - origin.0 - 20.0).max(12.0)
        } else {
            (area.right() - origin.0 - banner_w).max(8.0)
        };
        let banner_bottom = if fullscreen { 62.0 } else { 42.0 };
        div()
            .id("stream-audio-adm-banner")
            .occlude()
            .absolute()
            .left(px(banner_x))
            .bottom(px(banner_bottom))
            .w(px(banner_w))
            .p(px(8.))
            .rounded(px(9.))
            .bg(rgb(c.surface))
            .border_1()
            .border_color(rgb(self.boost_color(c)))
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(rgb(c.muted))
                    .child("Программный звук недоступен"),
            )
            .child(self.adm_fallback_button(cx))
            .into_any_element()
    }

    /// Compact viewer audio controls rendered inside `pip-settings-panel`.
    pub(super) fn pip_audio_controls(&mut self, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        if !self.has_audio() {
            return Vec::new();
        }
        self.stream_audio.slider_bounds = self.stream_audio.slider_bounds_cell.get();
        let label = if self.stream_audio.muted {
            format!("Звук: выключен · {}%", self.stream_audio.percent)
        } else {
            format!("Звук: включён · {}%", self.stream_audio.percent)
        };
        let mut items = vec![
            self.pip_panel_button("pip-settings-audio", label, false, 6, cx),
            self.stream_audio_slider(true, cx),
        ];
        if self.stream_audio.mode == ViewerAudioMode::MutedOnFailure {
            items.push(self.adm_fallback_button(cx));
        }
        items
    }

    pub(super) fn pip_adm_fallback_chip(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.pip_settings
            || !self.has_audio()
            || self.stream_audio.mode != ViewerAudioMode::MutedOnFailure
        {
            return None;
        }
        Some(
            div()
                .absolute()
                .left(px(6.))
                .right(px(6.))
                .bottom(px(6.))
                .occlude()
                .child(self.adm_fallback_button(cx))
                .into_any_element(),
        )
    }

    fn adm_fallback_button(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let c = self.colors();
        let boost = self.boost_color(c);
        div()
            .id("stream-audio-allow-adm-100")
            .debug_selector(|| "stream-audio-allow-adm-100".into())
            .h(px(24.))
            .w_full()
            .rounded(px(7.))
            .border_1()
            .border_color(rgb(boost))
            .bg(rgb(c.avatar_bg))
            .text_color(rgb(boost))
            .text_size(px(11.))
            .font_weight(gpui::FontWeight::BOLD)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .track_focus(&self.player_actions[11])
            .child("Слушать на 100%")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|panel, _, _, cx| panel.allow_stream_adm_100(cx)))
            .into_any_element()
    }

    fn stream_audio_slider(&mut self, compact: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        let c = self.colors();
        let percent = self.stream_audio.percent.min(MAX_STREAM_VOLUME_PERCENT);
        let muted = self.stream_audio.muted;
        let boosted = !muted && percent > 100;
        let ratio = f32::from(percent) / f32::from(MAX_STREAM_VOLUME_PERCENT);
        let fill_hex = if muted {
            c.muted
        } else if boosted {
            self.boost_color(c)
        } else {
            c.accent
        };
        let value_hex = if boosted {
            self.boost_color(c)
        } else if muted {
            c.muted
        } else {
            c.accent_text
        };
        let track_bg = rgb(c.avatar_bg);
        let tick_color = rgb(c.line);
        let fill_color = rgb(fill_hex);
        let row_h = if compact { 18.0 } else { 22.0 };
        let radius = if compact { 5.0 } else { HANDLE_RADIUS };
        let cell = self.stream_audio.slider_bounds_cell.clone();
        let canvas = gpui::canvas(
            move |bounds, _, _| {
                cell.set(Some(bounds));
                bounds
            },
            move |bounds, _, window, _| {
                let origin_x = f32::from(bounds.origin.x) + SLIDER_INSET;
                let width = (f32::from(bounds.size.width) - 2.0 * SLIDER_INSET).max(1.0);
                let fill = width * ratio;
                let y = f32::from(bounds.origin.y) + f32::from(bounds.size.height) / 2.0;
                let bar = |w: f32, color: gpui::Rgba| {
                    gpui::fill(
                        Bounds::new(
                            gpui::point(px(origin_x), px(y - TRACK_HEIGHT / 2.0)),
                            gpui::size(px(w), px(TRACK_HEIGHT)),
                        ),
                        color,
                    )
                    .corner_radii(px(TRACK_HEIGHT / 2.0))
                };
                window.paint_quad(bar(width, track_bg));
                window.paint_quad(
                    gpui::fill(
                        Bounds::new(
                            gpui::point(px(origin_x + width * 0.5 - 1.0), px(y - 4.0)),
                            gpui::size(px(2.0), px(8.0)),
                        ),
                        tick_color,
                    )
                    .corner_radii(px(1.0)),
                );
                if fill > 0.0 {
                    window.paint_quad(bar(fill, fill_color));
                }
                window.paint_quad(
                    gpui::fill(
                        Bounds::new(
                            gpui::point(px(origin_x + fill - radius), px(y - radius)),
                            gpui::size(px(radius * 2.0), px(radius * 2.0)),
                        ),
                        fill_color,
                    )
                    .corner_radii(px(radius)),
                );
            },
        )
        .w_full()
        .h(px(row_h));

        let focus = self.player_actions[10].clone();
        let down_cell = self.stream_audio.slider_bounds_cell.clone();
        let track = div()
            .id("stream-audio-slider-track")
            .debug_selector(|| "stream-audio-slider-track".into())
            .w_full()
            .h(px(row_h))
            .rounded(px(6.))
            .cursor_pointer()
            .track_focus(&focus)
            .tab_index(0)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |panel, event: &gpui::MouseDownEvent, window, cx| {
                    window.focus(&focus);
                    panel.stream_audio.dragging = true;
                    let bounds = down_cell.get().or(panel.stream_audio.slider_bounds);
                    panel.stream_audio.slider_bounds = bounds;
                    if let Some(bounds) = bounds {
                        let next = stream_slider_percent(bounds, f32::from(event.position.x));
                        panel.set_stream_audio_percent(next, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .on_key_down(
                cx.listener(move |panel, event: &gpui::KeyDownEvent, _, cx| {
                    let next = match event.keystroke.key.as_str() {
                        "left" | "down" => Some(percent.saturating_sub(1)),
                        "right" | "up" => Some(percent.saturating_add(1)),
                        "home" => Some(0),
                        "end" => Some(MAX_STREAM_VOLUME_PERCENT),
                        _ => None,
                    };
                    if let Some(next) = next {
                        panel.set_stream_audio_percent(next, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(canvas);

        let mut header = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap_1()
            .child(
                div()
                    .text_size(px(if compact { 10. } else { 12. }))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(c.fg))
                    .child("Громкость"),
            );
        let mut right = div().flex().items_center().gap_1();
        if boosted {
            right = right.child(
                div()
                    .id("stream-audio-boost")
                    .debug_selector(|| "stream-audio-boost".into())
                    .px(px(4.))
                    .rounded(px(4.))
                    .bg(rgb(c.avatar_bg))
                    .text_size(px(9.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(self.boost_color(c)))
                    .child("Усиление"),
            );
        }
        right = right.child(
            div()
                .id("stream-audio-slider-value")
                .debug_selector(|| "stream-audio-slider-value".into())
                .text_size(px(if compact { 10. } else { 12. }))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(rgb(value_hex))
                .child(format!("{percent}%")),
        );
        header = header.child(right);

        div()
            .id("stream-audio-slider")
            .debug_selector(|| "stream-audio-slider".into())
            .w_full()
            .flex()
            .flex_col()
            .gap(px(if compact { 1. } else { 4. }))
            .child(header)
            .child(track)
            .into_any_element()
    }

    #[cfg(test)]
    pub fn test_stream_audio_state(&self) -> (u16, bool, bool, ViewerAudioMode, bool) {
        (
            self.stream_audio.percent,
            self.stream_audio.muted,
            self.stream_audio.allow_adm_100,
            self.stream_audio.mode,
            self.stream_audio.popover_open,
        )
    }

    #[cfg(test)]
    pub fn test_take_stream_audio(&mut self) -> Option<(u64, StreamAudioConfig)> {
        self.handle
            .as_ref()
            .and_then(|handle| handle.take_stream_audio_for_tests())
    }

    #[cfg(test)]
    pub fn test_stream_audio_slider_bounds(&self) -> Option<Bounds<Pixels>> {
        self.stream_audio
            .slider_bounds_cell
            .get()
            .or(self.stream_audio.slider_bounds)
    }
}

#[cfg(test)]
#[path = "../app/player_audio_tests.rs"]
mod tests;
