//! Floating and fullscreen stream player. All positions are local to the
//! window, matching Go `layoutStreamPlayer` and `stream_player.go`.

use super::*;

impl VoicePanel {
    /// Whether the viewed stream is on the room surface: it is open and its
    /// owner is the room that the shell actually painted. Any other open
    /// viewer is a PiP.
    pub(super) fn viewer_in_room(&self) -> bool {
        self.player_open
            && self.room_painted
            && self.call_channel != 0
            && self.watching.as_ref().is_some_and(|publication| {
                publication.server_id == self.server
                    && publication.channel_id == self.room
                    && publication.channel_id == self.call_channel
            })
    }

    pub(super) fn viewer_pip_active(&self) -> bool {
        self.player_open && !self.viewer_in_room()
    }

    pub fn player_box(&self) -> Option<Rect> {
        if self.player_area.is_empty() {
            return None;
        }
        let pip = self.pip_active();
        if !pip && !self.viewer_in_room() {
            return None;
        }
        let width = if self.player_width <= 0.0 {
            if pip {
                voice_room::PIP_DEFAULT_WIDTH
            } else {
                PLAYER_DEFAULT_WIDTH
            }
        } else if pip && (self.player_width - PLAYER_DEFAULT_WIDTH).abs() < 0.5 {
            // The untouched room default is not a user resize: the compact
            // surface starts at its own 320 px width.
            voice_room::PIP_DEFAULT_WIDTH
        } else {
            self.player_width
        };
        let tabs = self.pip_tabs();
        let position = if self.player_placed {
            self.player_pos
        } else if pip {
            voice_room::pip_default_position(self.player_area, width, tabs)
        } else {
            (
                self.player_area.right() - width - 22.0,
                self.player_area.bottom() - (width * 9.0 / 16.0 + 76.0) - 22.0,
            )
        };
        Some(if pip {
            voice_room::pip_box(self.player_area, position, width, tabs)
        } else {
            voice_room::floating_stream_box(self.player_area, position, width)
        })
    }

    pub fn set_player_layout(&mut self, area: Rect, scale: f32) {
        self.scale = scale.max(0.1);
        self.set_player_area_and_place(area);
    }

    pub(crate) fn set_player_area_and_place(&mut self, area: Rect) {
        self.player_area = area;
        if let Some(player) = self.player_box() {
            self.player_pos = (player.x, player.y);
            self.player_placed = true;
        }
        // A window or room resize changes the picture surface even while the
        // stream is static, so the decoder needs the new size right away.
        self.sync_viewport();
    }

    /// The picture surface the player actually shows: the fullscreen picture
    /// while the player owns the window, the floating picture otherwise.
    pub(crate) fn picture_rect(&self) -> Option<Rect> {
        let player = self.player_box()?;
        if self.player_fullscreen && self.player_open {
            let geometry = voice_room::player_geometry(self.player_area, player, self.has_audio());
            return Some(geometry.fullscreen_picture);
        }
        if self.pip_active() {
            if self.active_pip_role() != pip::PipRole::Viewer {
                return None;
            }
            return Some(voice_room::pip_geometry(player, self.pip_tabs()).picture);
        }
        let geometry = voice_room::player_geometry(self.player_area, player, self.has_audio());
        Some(geometry.picture)
    }

    /// Physical pixels of the visible picture, at least 1x1. The decoder scales
    /// its output to this size, so it must match the surface on screen.
    pub(crate) fn viewport_pixels(&self) -> Option<(u32, u32)> {
        let picture = self.picture_rect()?;
        Some((
            (picture.w * self.scale).max(1.0) as u32,
            (picture.h * self.scale).max(1.0) as u32,
        ))
    }

    /// Send the visible picture size to the media worker only when it changed.
    /// The worker re-reads the latest decoded frame, which repaints a static
    /// stream at the new texture size without a new RTP frame.
    pub(crate) fn sync_viewport(&mut self) {
        let Some(viewport) = self.viewport_pixels() else {
            return;
        };
        if self.requested_viewport == Some(viewport) {
            return;
        }
        let Some(handle) = &self.handle else {
            return;
        };
        self.requested_viewport = Some(viewport);
        handle.set_viewport(viewport.0, viewport.1);
    }

    pub fn player_toggle_fullscreen(&mut self, window: &mut Window) {
        if !self.player_open {
            return;
        }
        if self.player_fullscreen {
            // `exit_fullscreen` already landed the keyboard on an action the
            // restored surface paints: the room player's fullscreen toggle or
            // the first painted PiP control. Overwriting it with the fullscreen
            // action would focus a control the compact PiP does not draw.
            self.exit_fullscreen(window);
            return;
        }
        self.player_fullscreen = true;
        self.player_drag = None;
        self.sync_screen_preview_demand(window);
        // Entering fullscreen switches from the floating picture to the whole
        // window; request it before the window resize arrives as well.
        self.sync_viewport();
        if !window.is_fullscreen() {
            window.toggle_fullscreen();
            self.owns_fullscreen = true;
        }
        window.focus(&self.player_actions[1]);
    }

    pub fn exit_fullscreen(&mut self, window: &mut Window) {
        if self.owns_fullscreen && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        self.owns_fullscreen = false;
        self.player_fullscreen = false;
        self.player_drag = None;
        self.stream_audio.popover_open = false;
        self.stream_audio.dragging = false;
        // Keep the local width and position: returning from fullscreen restores
        // the same floating box.
        if let Some(player) = self.player_box() {
            self.player_pos = (player.x, player.y);
        }
        self.sync_viewport();
        self.sync_screen_preview_demand(window);
        // Land on an action the restored surface really paints. The standard
        // player paints its fullscreen toggle, but the compact PiP has no such
        // button: its first action depends on the role and the phase, so a
        // hardcoded index could focus the settings of a starting or failed
        // publication, which is not painted at all.
        let target = if self.pip_active() {
            self.pip_exit_focus_index()
        } else {
            Some(1)
        };
        match target {
            Some(index) => window.focus(&self.player_actions[index]),
            // A stopping publication paints its close as a status instead of a
            // button, so no card action is a Tab stop. Keep the keyboard on the
            // panel rather than a dead control.
            None => window.focus(&self.focus),
        }
    }

    /// Returns whether the key belonged to the player.
    pub fn player_escape(&mut self, window: &mut Window) -> bool {
        if !self.player_open {
            return false;
        }
        if self.stream_audio.popover_open {
            self.stream_audio.popover_open = false;
            self.stream_audio.dragging = false;
            window.refresh();
            return true;
        }
        if !self.player_fullscreen {
            return false;
        }
        self.exit_fullscreen(window);
        true
    }

    pub fn player_key_f(&mut self, window: &mut Window) -> bool {
        if !self.player_open {
            return false;
        }
        let focused = self
            .player_actions
            .get(1)
            .is_some_and(|h| h.is_focused(window));
        if self.player_fullscreen || focused {
            self.player_toggle_fullscreen(window);
            return true;
        }
        false
    }

    pub fn player_fullscreen_focused(&self, window: &Window) -> bool {
        self.player_actions
            .get(1)
            .is_some_and(|handle| handle.is_focused(window))
    }

    pub fn player_pointer_down(&mut self, x: f32, y: f32) -> bool {
        let Some(player) = self.player_box() else {
            return false;
        };
        let pip = self.pip_active();
        if pip {
            // The compact header stops before the settings and close buttons,
            // so a click on either button never starts a drag.
            let geometry = voice_room::pip_geometry(player, self.pip_tabs());
            if geometry.corner.contains(x, y) {
                self.player_drag = Some(PlayerDrag {
                    kind: DragKind::Resize,
                    offset_x: 0.0,
                    offset_y: 0.0,
                });
                return true;
            }
            if geometry.header.contains(x, y) {
                self.player_drag = Some(PlayerDrag {
                    kind: DragKind::Move,
                    offset_x: x - player.x,
                    offset_y: y - player.y,
                });
                return true;
            }
            return false;
        }
        if self.player_fullscreen {
            return false;
        }
        let geometry = voice_room::player_geometry(self.player_area, player, self.has_audio());
        if geometry.corner.contains(x, y) {
            self.player_drag = Some(PlayerDrag {
                kind: DragKind::Resize,
                offset_x: 0.0,
                offset_y: 0.0,
            });
            return true;
        }
        if geometry.header.contains(x, y) {
            self.player_drag = Some(PlayerDrag {
                kind: DragKind::Move,
                offset_x: x - player.x,
                offset_y: y - player.y,
            });
            return true;
        }
        false
    }

    pub fn player_pointer_moved(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        let (Some(drag), Some(player)) = (self.player_drag, self.player_box()) else {
            return;
        };
        let pip = self.pip_active();
        match drag.kind {
            DragKind::Move => {
                self.player_pos = (x - drag.offset_x, y - drag.offset_y);
            }
            DragKind::Resize => {
                let min = if pip {
                    voice_room::PIP_MIN_WIDTH
                } else {
                    voice_room::PLAYER_MIN_WIDTH
                };
                self.player_width = (x - player.x + 3.0).max(min);
            }
        }
        if let Some(player) = self.player_box() {
            self.player_pos = (player.x, player.y);
        }
        self.player_placed = true;
        cx.notify();
    }

    pub fn player_pointer_up(&mut self) {
        if self.player_drag.is_some() {
            self.player_placed = true;
            self.sync_viewport();
        }
        self.player_drag = None;
    }

    pub fn player_dragging(&self) -> bool {
        self.player_drag.is_some()
    }

    pub fn player_double_click(&mut self, window: &mut Window) {
        self.player_toggle_fullscreen(window);
    }

    pub(super) fn has_audio(&self) -> bool {
        self.watching
            .as_ref()
            .is_some_and(|publication| publication.has_audio)
    }

    pub fn fullscreen_player_active(&self) -> bool {
        self.fullscreen_player()
    }

    #[cfg(test)]
    pub fn player_open(&self) -> bool {
        self.player_open
    }

    /// Occlude underlying layers while keeping player drag/resize pointer
    /// tracking active over the floating card or PiP surface.
    pub(super) fn attach_player_drag_handlers(
        &self,
        card: gpui::Stateful<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        card.occlude()
            .on_mouse_move(cx.listener(|panel, event: &gpui::MouseMoveEvent, _, cx| {
                let pressed = event.pressed_button == Some(MouseButton::Left);
                if panel.stream_audio_dragging() {
                    panel.stream_audio_pointer_moved(event.position.x.into(), pressed, cx);
                }
                if !panel.player_dragging() {
                    return;
                }
                if !pressed {
                    panel.player_pointer_up();
                    cx.notify();
                    return;
                }
                let point = event.position;
                panel.player_pointer_moved(point.x.into(), point.y.into(), cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|panel, _, _, cx| {
                    panel.stream_audio_pointer_up(cx);
                    if panel.player_dragging() {
                        panel.player_pointer_up();
                        cx.notify();
                    }
                }),
            )
    }
}

impl VoicePanel {
    fn player_labels(&self) -> (String, String, String) {
        if let Some(watching) = &self.watching {
            (
                self.rooms
                    .get(&watching.channel_id)
                    .map(|room| room.name.clone())
                    .unwrap_or_else(|| "Трансляция экрана".into()),
                watching.codec.to_uppercase(),
                self.member_name(watching.publisher_user_id),
            )
        } else {
            ("Трансляция экрана".into(), String::new(), String::new())
        }
    }

    pub(super) fn player_status_line(&self) -> String {
        let error = if self.stream_audio_error.is_empty() {
            &self.stream_error
        } else {
            &self.stream_audio_error
        };
        voice_room::player_status(
            &self.stream_status,
            error,
            self.frame.is_some(),
            self.stream_connected,
        )
    }

    /// Floating player or PiP overlay in window coordinates. `None` when
    /// closed or while the top-layer fullscreen overlay owns the window.
    pub fn player_overlay(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if self.fullscreen_player() {
            return None;
        }
        if self.viewer_in_room() {
            return self.room_player_overlay(cx);
        }
        if self.pip_active() {
            return self.pip_overlay(cx);
        }
        None
    }

    /// Fullscreen stream player rendered in the shell's top layer across the
    /// entire viewport `(0, 0, vw, vh)`.
    pub fn fullscreen_player_overlay(
        &mut self,
        area: Rect,
        scale: f32,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.fullscreen_player() {
            return None;
        }
        self.set_player_layout(area, scale);
        Some(self.fullscreen_overlay(cx))
    }

    fn room_player_overlay(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.player_open {
            return None;
        }
        let player = self.player_box()?;
        let c = self.colors();
        let (title, codec, publisher) = self.player_labels();
        let status = self.player_status_line();
        let geometry = voice_room::player_geometry(self.player_area, player, self.has_audio());
        let local = |rect: Rect| Rect::new(rect.x - player.x, rect.y - player.y, rect.w, rect.h);
        let header = local(geometry.header);
        let picture = local(geometry.picture);
        let corner = local(geometry.corner);
        let fullscreen_button = local(geometry.fullscreen);
        let close = local(geometry.close);
        let audio = geometry.audio.map(local);

        let mut picture_div = div()
            .id("stream-picture")
            .debug_selector(|| "voice-player-picture".into())
            .absolute()
            .left(px(picture.x))
            .top(px(picture.y))
            .w(px(picture.w))
            .h(px(picture.h))
            .overflow_hidden()
            .bg(rgb(0x080808))
            .on_click(cx.listener(|panel, event: &gpui::ClickEvent, window, _| {
                if event.click_count() == 2 {
                    panel.player_double_click(window);
                }
            }));
        if let Some(image) = self.frame.clone() {
            picture_div = picture_div.child(
                img(image)
                    .w_full()
                    .h_full()
                    .object_fit(gpui::ObjectFit::Contain),
            );
        }
        if !status.is_empty() {
            picture_div = picture_div.child(
                div()
                    .absolute()
                    .left(px(8.))
                    .top(px((picture.h - 34.) / 2.))
                    .w(px((picture.w - 16.).max(0.)))
                    .h(px(34.))
                    .rounded(px(8.))
                    .bg(gpui::rgba(0x000000b3))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.))
                    .truncate()
                    .child(status),
            );
        }
        let mut card = self
            .attach_player_drag_handlers(
                div()
                    .id("stream-player")
                    .debug_selector(|| "voice-player".into())
                    .absolute()
                    .left(px(player.x))
                    .top(px(player.y))
                    .w(px(player.w))
                    .h(px(player.h))
                    .rounded(px(12.))
                    .bg(rgb(c.surface))
                    .border_1()
                    .border_color(rgb(c.line))
                    .shadow_lg(),
                cx,
            )
            .child(picture_div)
            .child(
                div()
                    .id("stream-player-header")
                    .absolute()
                    .left(px(header.x))
                    .top(px(header.y))
                    .w(px(header.w))
                    .h(px(header.h))
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_move()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|panel, event: &gpui::MouseDownEvent, _, _| {
                            let point = event.position;
                            panel.player_pointer_down(point.x.into(), point.y.into());
                        }),
                    )
                    .child(super::view::vector_icon(
                        "icons/grip.svg",
                        13.,
                        rgb(c.muted),
                    ))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::BOLD)
                            .truncate()
                            .child(title),
                    ),
            )
            .child(
                div()
                    .id("stream-fullscreen")
                    .absolute()
                    .left(px(fullscreen_button.x))
                    .top(px(fullscreen_button.y))
                    .w(px(fullscreen_button.w))
                    .h(px(fullscreen_button.h))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .track_focus(&self.player_actions[1])
                    .rounded(px(6.))
                    .hover(|s| s.bg(rgb(c.avatar_bg)))
                    .on_click(
                        cx.listener(|panel, _, window, _| panel.player_toggle_fullscreen(window)),
                    )
                    .child(super::view::vector_icon(
                        "icons/maximize.svg",
                        14.,
                        rgb(c.fg),
                    )),
            )
            .child(
                div()
                    .id("stream-close")
                    .absolute()
                    .left(px(close.x))
                    .top(px(close.y))
                    .w(px(close.w))
                    .h(px(close.h))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .track_focus(&self.player_actions[2])
                    .rounded(px(6.))
                    .hover(|s| s.bg(rgb(c.danger_bg)))
                    .on_click(cx.listener(|panel, _, window, cx| panel.leave_stream(window, cx)))
                    .child(super::view::vector_icon("icons/close.svg", 13., rgb(c.fg))),
            )
            .child(
                div()
                    .absolute()
                    .left(px(13.))
                    .top(px(player.h - 34.))
                    .max_w(px((player.w - 130.).max(40.)))
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .truncate()
                    .child(publisher),
            )
            .child(
                div()
                    .absolute()
                    .left(px(13.))
                    .top(px(player.h - 17.))
                    .text_size(px(10.))
                    .text_color(rgb(c.muted))
                    .child(codec),
            )
            .child(
                div()
                    .absolute()
                    .left(px(corner.x))
                    .top(px(corner.y))
                    .w(px(corner.w))
                    .h(px(corner.h))
                    .cursor_nwse_resize()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|panel, event: &gpui::MouseDownEvent, _, _| {
                            let point = event.position;
                            panel.player_pointer_down(point.x.into(), point.y.into());
                        }),
                    ),
            );
        if let Some(audio) = audio {
            for element in self.player_audio_controls(audio, (0.0, 0.0), false, cx) {
                card = card.child(element);
            }
        }
        Some(card.into_any_element())
    }

    fn fullscreen_overlay(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let c = self.colors();
        let area = self.player_area;
        let status = self.player_status_line();
        let geometry = voice_room::player_geometry(area, area, self.has_audio());
        let picture = geometry.fullscreen_picture;
        let exit = geometry.fullscreen_exit;
        let audio = geometry.fullscreen_audio;
        let mut root = div()
            .id("stream-fullscreen-player")
            .debug_selector(|| "stream-fullscreen-player".into())
            .key_context("VoiceRoom")
            .occlude()
            .absolute()
            .left(px(area.x))
            .top(px(area.y))
            .w(px(area.w))
            .h(px(area.h))
            .bg(rgb(0x060606))
            .on_mouse_move(cx.listener(|panel, event: &gpui::MouseMoveEvent, _, cx| {
                let pressed = event.pressed_button == Some(MouseButton::Left);
                panel.stream_audio_pointer_moved(event.position.x.into(), pressed, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|panel, _, _, cx| panel.stream_audio_pointer_up(cx)),
            );
        let mut frame = div()
            .id("stream-fullscreen-picture")
            .absolute()
            .left(px(0.))
            .top(px(0.))
            .w(px(picture.w))
            .h(px(picture.h))
            .on_click(cx.listener(|panel, event: &gpui::ClickEvent, window, _| {
                if event.click_count() == 2 {
                    panel.exit_fullscreen(window);
                }
            }));
        if let Some(image) = self.frame.clone() {
            frame = frame.child(
                img(image)
                    .w_full()
                    .h_full()
                    .object_fit(gpui::ObjectFit::Contain),
            );
        }
        if !status.is_empty() {
            frame = frame.child(
                div()
                    .absolute()
                    .left(px(8.))
                    .top(px((picture.h - 34.) / 2.))
                    .w(px((picture.w - 16.).max(0.)))
                    .h(px(34.))
                    .rounded(px(8.))
                    .bg(gpui::rgba(0x000000b3))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.))
                    .child(status),
            );
        }
        root = root.child(frame).child(
            div()
                .id("stream-exit-full")
                .debug_selector(|| "stream-exit-full".into())
                .absolute()
                .left(px(exit.x - area.x))
                .top(px(exit.y - area.y))
                .w(px(exit.w))
                .h(px(exit.h))
                .rounded(px(10.))
                .bg(rgb(c.surface))
                .border_1()
                .border_color(rgb(c.line))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(13.))
                .track_focus(&self.player_actions[1])
                .on_click(cx.listener(|panel, _, window, _| panel.exit_fullscreen(window)))
                .child("Выйти из полного экрана"),
        );
        if let Some(audio) = audio {
            for element in self.player_audio_controls(audio, (area.x, area.y), true, cx) {
                root = root.child(element);
            }
        }
        root.into_any_element()
    }
}

impl VoicePanel {
    pub fn leave_stream(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // One explicit leave for the current selection. A repeated close after
        // the selection is gone must not send another `stream.leave`.
        if let Some(selection) = self.watching_selection {
            if let Some(handle) = &self.handle {
                handle.leave_stream(selection);
            }
            self.watching_selection = None;
        }
        // A viewer closed from its PiP while fullscreen must release the window
        // it made fullscreen: `close_player` alone would leave it owned.
        self.close_player_in_window(window);
        cx.notify();
    }

    pub(super) fn close_player(&mut self, window: &mut Window) {
        self.clear_player_frame(window);
        self.watching = None;
        self.watching_selection = None;
        // Advance the player epoch so any armed coalescing deadline stops.
        self.frame_ticker = self.frame_ticker.wrapping_add(1);
        self.frame_deadline_armed = false;
        self.last_frame_at = None;
        self.player_open = false;
        // The fullscreen view belongs to the player that is gone. The window
        // ownership flag stays set, so a later window-aware exit (`leave`) still
        // releases the window instead of leaving an empty fullscreen.
        self.player_fullscreen = false;
        self.pip_settings = false;
        self.pip_restore_focus = false;
        // The next player may be served by another handle; its first viewport
        // must reach that worker even if the size matches the closed player.
        self.requested_viewport = None;
        self.stream_status.clear();
        self.stream_error.clear();
        self.stream_audio_error.clear();
        self.stream_connected = false;
        self.close_player_audio();
        self.player_drag = None;
    }

    pub(super) fn close_player_in_window(&mut self, window: &mut Window) {
        if self.player_fullscreen || self.owns_fullscreen {
            self.exit_fullscreen(window);
        }
        self.close_player(window);
    }
}
