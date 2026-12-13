use super::*;

impl Render for Voxhold {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.finish_personal_cleanup(window, cx);
        let viewport = window.viewport_size();
        self.viewport = (viewport.width.into(), viewport.height.into());
        if !self.ui_scale_pinned {
            self.ui_scale = window.scale_factor();
        }
        let (vw, vh) = self.viewport;
        let p = self.palette;
        let mut root = div()
            .relative()
            .size_full()
            .font_family(theme::UI_FONT)
            .bg(ink(p.bg))
            .text_color(ink(p.fg))
            .capture_key_down(cx.listener(|s, event: &gpui::KeyDownEvent, window, cx| {
                #[cfg(feature = "voxhold-media")]
                if s.record_shortcut_key(event, cx) {
                    cx.stop_propagation();
                    return;
                }
                #[cfg(feature = "voxhold-media")]
                if s.screen_picker_key_down(event, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                #[cfg(feature = "voxhold-media")]
                if s.voice_key_down(event, window, cx) {
                    cx.stop_propagation();
                    return;
                }
                match event.keystroke.key.as_str() {
                    "escape" => {
                        if s.media.viewer.is_some() {
                            s.close_viewer(window);
                            #[cfg(feature = "voxhold-media")]
                            s.sync_push_to_talk_block(cx);
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        if s.recordings_dialog.is_some() {
                            s.close_recordings(true, window, cx);
                            #[cfg(feature = "voxhold-media")]
                            s.sync_push_to_talk_block(cx);
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        if s.show_thread {
                            s.close_thread(window, cx);
                            cx.stop_propagation();
                            return;
                        }
                        if s.member_menu.take().is_some() || s.channel_menu.take().is_some() {
                            s.end_slider_drag();
                            #[cfg(feature = "voxhold-media")]
                            s.sync_push_to_talk_block(cx);
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        if s.show_members && s.viewport.0 <= layout::COMPACT_MAX_WIDTH {
                            s.set_members_open(false, cx);
                            cx.stop_propagation();
                            return;
                        }
                        if s.active_settings.is_some() {
                            s.close_settings(true, window, cx);
                            #[cfg(feature = "voxhold-media")]
                            s.sync_push_to_talk_block(cx);
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        if s.update.panel_open {
                            s.close_update_panel(cx);
                            #[cfg(feature = "voxhold-media")]
                            s.sync_push_to_talk_block(cx);
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        s.show_search = false;
                        s.message_menu = None;
                        // A pending forward keeps its modal and retry keys.
                        s.close_forward(cx);
                        s.close_edit();
                        s.confirm_delete = None;
                        s.show_channels = false;
                        s.show_servers = false;
                        #[cfg(feature = "voxhold-media")]
                        s.sync_push_to_talk_block(cx);
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "f5" if s.client.is_some() => {
                        if s.in_conversation() {
                            // A DM has no channel ACL; F5 refreshes its own
                            // history even while a channel reload is pending.
                            s.refresh_history(window, cx);
                        } else if s.access_pending {
                            s.invalidate_access(window, cx);
                        } else {
                            s.refresh_history(window, cx);
                        }
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .on_drop(cx.listener(|s, paths: &gpui::ExternalPaths, _window, cx| {
                s.drop_files(paths.paths().to_vec(), cx);
            }))
            .capture_key_up(cx.listener(|_s, _event: &gpui::KeyUpEvent, _window, _cx| {
                #[cfg(feature = "voxhold-media")]
                if _s.voice_key_up(_event, _window, _cx) {
                    _cx.stop_propagation();
                }
            }))
            .on_modifiers_changed(cx.listener(
                |_s, _event: &gpui::ModifiersChangedEvent, _, _cx| {
                    #[cfg(feature = "voxhold-media")]
                    if _s.voice_modifiers_changed(_event.modifiers, _cx) {
                        _cx.stop_propagation();
                    }
                },
            ))
            .on_mouse_move(cx.listener(|s, event: &gpui::MouseMoveEvent, window, cx| {
                #[cfg(feature = "voxhold-media")]
                s.voice_pointer_moved(
                    event.position,
                    event.pressed_button == Some(MouseButton::Left),
                    cx,
                );
                #[cfg(feature = "voxhold-media")]
                if let Some(voice) = &s.voice {
                    if voice.read(cx).stream_audio_dragging() {
                        let pressed = event.pressed_button == Some(MouseButton::Left);
                        let x: f32 = event.position.x.into();
                        voice.update(cx, |panel, cx| {
                            panel.stream_audio_pointer_moved(x, pressed, cx);
                        });
                    }
                }
                s.slider_pointer_moved(event, window, cx);
                if let Some(drag) = s.scrollbar_drag {
                    if event.pressed_button != Some(MouseButton::Left) {
                        s.scrollbar_drag = None;
                        s.history_list.scrollbar_drag_ended();
                        cx.notify();
                        return;
                    }
                    let y: f32 = event.position.y.into();
                    let ratio = ((y - drag.grab - drag.top) / (drag.height - drag.thumb).max(1.))
                        .clamp(0., 1.);
                    let max: f32 = s.history_list.max_offset_for_scrollbar().height.into();
                    s.history_list
                        .set_offset_from_scrollbar(gpui::point(px(0.), px(ratio * max)));
                    cx.notify();
                    return;
                }
                let Some(drag) = s.drag else { return };
                if event.pressed_button != Some(MouseButton::Left) {
                    s.drag = None;
                    s.save_shell();
                    cx.notify();
                    return;
                }
                let x: f32 = event.position.x.into();
                match drag.side {
                    SplitterSide::Channels => {
                        s.shell.channel_width =
                            layout::proposed_width(drag.side, x, drag.grab_offset);
                    }
                    SplitterSide::Members => {
                        s.shell.members_width =
                            layout::members_width_from_pointer(s.viewport.0, x, drag.grab_offset);
                    }
                }
                s.shell = s.shell.normalized();
                s.drag = Some(SplitterDrag {
                    last_width: match drag.side {
                        SplitterSide::Channels => s.shell.channel_width,
                        SplitterSide::Members => s.shell.members_width,
                    },
                    ..drag
                });
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|s, _, _, cx| {
                    #[cfg(feature = "voxhold-media")]
                    s.voice_pointer_released(cx);
                    #[cfg(feature = "voxhold-media")]
                    if let Some(voice) = &s.voice {
                        if voice.read(cx).stream_audio_dragging() {
                            voice.update(cx, |panel, cx| panel.stream_audio_pointer_up(cx));
                        }
                    }
                    s.end_slider_drag();
                    if s.scrollbar_drag.take().is_some() {
                        s.history_list.scrollbar_drag_ended();
                        cx.notify();
                    }
                    if s.drag.take().is_some() {
                        s.save_shell();
                        cx.notify();
                    }
                }),
            );
        #[cfg(feature = "voxhold-media")]
        {
            root = root
                .on_action(cx.listener(|s, _: &voice_panel::VoiceTab, window, cx| {
                    if let Some(voice) = &s.voice {
                        voice.update(cx, |panel, cx| {
                            if panel.screen_share_open() {
                                panel.screen_share_key("tab", false, window, cx);
                            } else {
                                panel.cycle_focus(false, window, cx);
                            }
                        });
                    }
                    cx.stop_propagation();
                }))
                .on_action(cx.listener(|s, _: &voice_panel::VoiceTabPrev, window, cx| {
                    if let Some(voice) = &s.voice {
                        voice.update(cx, |panel, cx| {
                            if panel.screen_share_open() {
                                panel.screen_share_key("tab", true, window, cx);
                            } else {
                                panel.cycle_focus(true, window, cx);
                            }
                        });
                    }
                    cx.stop_propagation();
                }));
        }
        if self.client.is_none() {
            if self.startup_restoring {
                // The one startup check owns the first frames; neither the
                // address nor the login form is painted until it settles or
                // the user cancels it.
                root = root.child(self.render_startup(window, cx));
                if matches!(self.update.phase, crate::update::UpdatePhase::Installing) {
                    root = root.child(self.update_install_overlay());
                }
                return root.into_any_element();
            }
            if !self.initial_focus_done {
                self.initial_focus_done = true;
                // Focus after the first manual frame so the field's focus handle
                // is mounted, matching the Go `RequestFocus(user)` call.
                let weak = cx.entity().downgrade();
                window.on_next_frame(move |window, cx| {
                    if let Some(view) = weak.upgrade() {
                        view.update(cx, |s, cx| {
                            let entity = if s.auth.is_instance() {
                                s.instance.clone()
                            } else {
                                s.username.clone()
                            };
                            entity.update(cx, |input, cx| input.focus(window, cx));
                        });
                    }
                });
            }
            root = root.child(self.render_auth(window, cx));
            if matches!(self.update.phase, crate::update::UpdatePhase::Installing) {
                root = root.child(self.update_install_overlay());
            }
            return root.into_any_element();
        }
        if !self.shell_initialized {
            self.shell_initialized = true;
            // Go hides the members drawer on first creation for narrow windows;
            // the saved value is kept for the next wide start.
            self.show_members = self.shell.members_open && vw > layout::COMPACT_MAX_WIDTH;
            self.load_channel_members(cx);
        }
        let mobile = vw <= layout::MOBILE_MAX_WIDTH;
        *self.recordings_live.borrow_mut() = if self.conversation.is_none() {
            self.recordings
                .live(self.channel, super::recordings_ops::now_secs())
                .map(|record| record.owner_username)
        } else {
            None
        };
        let channels_open = !mobile || self.show_channels;
        let members_open = self.show_members && !self.personal_mode;
        let l = layout::compute_layout(vw, vh, self.shell, channels_open, members_open);
        #[cfg(feature = "voxhold-media")]
        self.sync_push_to_talk_block(cx);
        #[cfg(feature = "voxhold-media")]
        self.refresh_voice_call(window, cx);
        if self.fullscreen_player_open(cx) || self.media.viewer.is_some() {
            self.update.hover = false;
            self.hovered_message = 0;
        }
        let personal_empty = self.personal_mode && self.conversation.is_none();
        let voice_room = !personal_empty && self.voice_room_visible();
        let room_chat = voice_room && self.voice_chat_open();
        let _ = room_chat;
        #[cfg(feature = "voxhold-media")]
        if self.fullscreen_player_open(cx) {
            if let Some(voice) = self.voice.clone() {
                let area = crate::voice_room::Rect::new(0., 0., vw, vh);
                let scale = window.scale_factor();
                if let Some(overlay) = voice.update(cx, |panel, cx| {
                    panel.set_room_painted(voice_room);
                    panel.set_dock_visible(false);
                    panel.fullscreen_player_overlay(area, scale, window, cx)
                }) {
                    root = root.child(overlay);
                    if let Some(notice) = self.notice_overlay() {
                        root = root.child(notice);
                    }
                    if self.tray_close_blocked {
                        root = root.child(self.render_fullscreen_tray_banner(cx));
                    }
                    if matches!(self.update.phase, crate::update::UpdatePhase::Installing) {
                        root = root.child(self.update_install_overlay());
                    }
                    return root.into_any_element();
                }
            }
        }
        #[cfg(feature = "voxhold-media")]
        let leaf_only_repaint = self
            .voice
            .as_ref()
            .is_some_and(|voice| voice.update(cx, |panel, _| panel.take_leaf_only_repaint()));
        #[cfg(not(feature = "voxhold-media"))]
        let leaf_only_repaint = false;
        if !leaf_only_repaint {
            self.shell_cache_parity = !self.shell_cache_parity;
        }
        #[cfg(feature = "voxhold-media")]
        if let Some(voice) = &self.voice {
            voice.update(cx, |panel, _| {
                panel.set_room_painted(voice_room);
            });
        }
        let cache_width = vw + if self.shell_cache_parity { 0.0 } else { 1.0 };
        let mut cached_style = gpui::StyleRefinement::default();
        cached_style.position = Some(gpui::Position::Absolute);
        cached_style.inset.left = Some(px(0.).into());
        cached_style.inset.top = Some(px(0.).into());
        cached_style.size.width = Some(px(cache_width).into());
        cached_style.size.height = Some(px(vh).into());
        root = root.child(gpui::AnyView::from(self.cached_shell.clone()).cached(cached_style));
        #[cfg(feature = "voxhold-media")]
        if voice_room {
            if let Some(voice) = self.voice.clone() {
                let header_height = if mobile { 58. } else { 67. };
                let room_height = (l.chat.h - header_height).max(120.);
                let area = layout::Rect::new(0., 0., l.chat.w, room_height);
                let split = layout::voice_chat_layout(area, room_chat);
                voice.update(cx, |panel, cx| {
                    if panel.set_room_size(split.room.w, split.room.h) {
                        cx.notify();
                    }
                });
                root = root.child(
                    div()
                        .id("voice-room-pane")
                        .debug_selector(|| "voice-room-pane".into())
                        .absolute()
                        .left(px(l.chat.x + split.room.x))
                        .top(px(l.chat.y + header_height + split.room.y))
                        .w(px(split.room.w.max(1.)))
                        .h(px(split.room.h.max(1.)))
                        .overflow_hidden()
                        .child(voice),
                );
            }
        }
        if mobile {
            #[cfg(feature = "voxhold-media")]
            if let Some(voice) = &self.voice {
                voice.update(cx, |panel, _| panel.set_dock_visible(false));
            }
            root = self.render_workspace_chrome(root, &l, true, window, cx);
        } else if l.compact && l.is_members_open() {
            root = self.render_members_drawer(root, &l, window, cx);
        }
        // The floating player and the compact PiP sit above the channel
        // content but below every modal layer painted later in this function.
        // Fullscreen already returned early above.
        #[cfg(feature = "voxhold-media")]
        if let Some(voice) = self.voice.clone() {
            let area =
                crate::voice_room::Rect::new(0., 0., vw, if mobile { l.bottom.y } else { vh });
            let scale = window.scale_factor();
            let overlay = voice.update(cx, |panel, cx| {
                panel.set_player_layout(area, scale);
                panel.player_overlay(window, cx)
            });
            if let Some(overlay) = overlay {
                root = root.child(overlay);
            }
        }
        root = self.render_workspace_overlays(root, &l, mobile, window, cx);
        root.into_any_element()
    }
}

impl Voxhold {
    pub(super) fn render_cached_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        #[cfg(test)]
        {
            self.render_count = self.render_count.saturating_add(1);
        }
        let p = self.palette;
        let (vw, vh) = self.viewport;
        let mobile = vw <= layout::MOBILE_MAX_WIDTH;
        let channels_open = !mobile || self.show_channels;
        let members_open = self.show_members && !self.personal_mode;
        let l = layout::compute_layout(vw, vh, self.shell, channels_open, members_open);
        *self.recordings_live.borrow_mut() = if self.conversation.is_none() {
            self.recordings
                .live(self.channel, super::recordings_ops::now_secs())
                .map(|record| record.owner_username)
        } else {
            None
        };
        let personal_empty = self.personal_mode && self.conversation.is_none();
        let selected = self.channels.iter().find(|c| c.id == self.channel).cloned();
        let readable = self.conversation.is_some() || self.channel_chat_readable(self.channel);
        let writable = self.conversation.is_some() || self.channel_chat_writable(self.channel);
        let thread_active = self.show_thread && self.thread.is_some();
        let voice_room = !personal_empty && self.voice_room_visible();
        let room_chat = voice_room && self.voice_chat_open();
        let _ = room_chat;
        // The focus ring is rebuilt from these flags on every Tab press, so
        // they must describe this frame, not the previous one. The dock starts
        // hidden and only `voice_dock()` raises it after it actually paints;
        // the room flag is the same predicate that chooses `history` below.
        #[cfg(feature = "voxhold-media")]
        if let Some(voice) = &self.voice {
            voice.update(cx, |panel, _| {
                panel.set_room_painted(voice_room);
                if !mobile {
                    panel.set_dock_visible(false);
                }
            });
        }
        let mut root = div().relative().size_full();
        if !mobile {
            root = root.child(
                div()
                    .absolute()
                    .left(px(l.rail.x))
                    .top(px(l.rail.y))
                    .w(px(l.rail.w))
                    .h(px(l.rail.h))
                    .child(self.rail(window, cx)),
            );
        }
        let history = if personal_empty {
            self.personal_center(window, cx)
        } else if voice_room {
            div().into_any_element()
        } else if let Some(thread) = self.thread.clone().filter(|_| thread_active) {
            div()
                .flex_1()
                .min_h(px(0.))
                .child(thread)
                .into_any_element()
        } else {
            self.render_history(window, cx, l.chat, mobile, false)
        };
        let title = if personal_empty {
            if self.messaging.creator.is_some() {
                "Новый разговор".into()
            } else {
                "Сообщения".into()
            }
        } else if let Some(conversation) = &self.conversation {
            inbox::conversation_title(conversation, self.self_user_id)
        } else {
            selected
                .as_ref()
                .map(|c| c.name.clone())
                .unwrap_or_else(|| "Выберите канал".into())
        };
        let explanation = if self.conversation.is_some() {
            ""
        } else {
            selected
                .as_ref()
                .map(|c| {
                    if c.e2ee_required {
                        "Этот канал требует E2EE; сообщения недоступны."
                    } else if c.kind == "voice" && !c.readable() {
                        "Нет доступа к голосовому каналу."
                    } else {
                        ""
                    }
                })
                .unwrap_or("")
        };
        let mut chat = div().relative().size_full().flex().flex_col().bg(ink(p.bg));
        let show_labels = l.chat.w > 860.0 && !mobile;
        let header = self.render_chat_header(
            title,
            mobile,
            show_labels,
            voice_room,
            room_chat,
            personal_empty,
            cx,
        );
        chat = chat.child(header);
        if self.in_conversation()
            && (self.messaging.leave_confirm || !self.messaging.leave_error.is_empty())
        {
            let mut bar = div()
                .px(px(16.))
                .py(px(6.))
                .flex()
                .items_center()
                .gap_3()
                .text_size(px(12.))
                .border_b_1()
                .border_color(ink(p.line))
                .child("Покинуть беседу?");
            if !self.messaging.leave_error.is_empty() {
                bar = bar.child(
                    div()
                        .text_color(ink(p.danger))
                        .child(self.messaging.leave_error.clone()),
                );
            }
            bar = bar
                .child(
                    div()
                        .id("conversation-leave-yes")
                        .debug_selector(|| "conversation-leave-yes".into())
                        .cursor_pointer()
                        .text_color(ink(p.danger))
                        .on_click(
                            cx.listener(|s, _, window, cx| {
                                s.confirm_leave_conversation(window, cx)
                            }),
                        )
                        .child("Да"),
                )
                .child(
                    div()
                        .id("conversation-leave-no")
                        .debug_selector(|| "conversation-leave-no".into())
                        .cursor_pointer()
                        .text_color(ink(p.muted))
                        .on_click(cx.listener(|s, _, _, cx| s.cancel_leave_conversation(cx)))
                        .child("Нет"),
                );
            chat = chat.child(bar);
        }
        chat = chat.child(history);
        // The channel ACL banner belongs to the channel surface. Personal mode
        // (an open DM, the empty personal center or the creator) keeps its own
        // content while the reload runs and must not paint this block.
        if self.access_pending && !self.personal_mode {
            let status = div()
                .id("channel-access-pending")
                .debug_selector(|| "channel-access-pending".into())
                .p_2()
                .text_color(ink(p.muted));
            chat = chat.child(if self.access_reload_in_flight {
                status.child("Проверяем доступ…")
            } else {
                status.child(
                    div()
                        .id("retry-channel-access")
                        .cursor_pointer()
                        .child("Повторить проверку доступа")
                        .on_click(cx.listener(|s, _, window, cx| s.invalidate_access(window, cx))),
                )
            });
        }
        // The account socket ended and the outer loop is between attempts. The
        // loaded history and composer stay mounted; this is only a status line
        // in the existing chat area until a fresh `ready` confirms the socket.
        if let Some(line) = super::realtime::reconnect_status_line(self.realtime_reconnecting) {
            chat = chat.child(
                div()
                    .id("chat-reconnecting")
                    .debug_selector(|| "chat-reconnecting".into())
                    .px(px(16.))
                    .pb(px(6.))
                    .text_size(px(12.))
                    .text_color(ink(p.muted))
                    .child(line),
            );
        }
        if !explanation.is_empty() {
            chat = chat.child(
                div()
                    .px(px(16.))
                    .pb(px(6.))
                    .text_size(px(12.))
                    .text_color(ink(p.muted))
                    .child(explanation),
            );
        }
        // A tray failure is a separate banner: another error may replace
        // `self.error` at any time, but the blocked close hook still needs the
        // exit path. The same text is not painted twice.
        let has_tray_error = self.tray_close_blocked;
        let show_error = !self.error.is_empty()
            && !(self.tray_close_blocked && self.error == self.tray_error_text());
        if show_error {
            chat = chat.child(
                div()
                    .px(px(16.))
                    .pb(px(6.))
                    .text_size(px(12.))
                    .text_color(ink(p.danger))
                    .child(self.error.clone()),
            );
        }
        if has_tray_error {
            chat = chat.child(self.render_tray_error_banner(cx));
        }
        if readable && !thread_active && !voice_room {
            if let Some(attachments) = &self.attachments {
                chat = chat.child(attachments.clone());
            }
        }
        if writable && !thread_active && !voice_room {
            chat = chat.child(self.render_composer(cx, false));
        }
        #[cfg(feature = "voxhold-media")]
        if voice_room && room_chat {
            let header_height = if mobile { 58. } else { 67. };
            let room_height = (l.chat.h - header_height).max(120.);
            let area = layout::Rect::new(0., 0., l.chat.w, room_height);
            let split = layout::voice_chat_layout(area, true);
            if let Some(panel) = split.chat {
                let absolute = layout::Rect::new(
                    l.chat.x + panel.x,
                    l.chat.y + header_height + panel.y,
                    panel.w,
                    panel.h,
                );
                let local = layout::Rect::new(panel.x, header_height + panel.y, panel.w, panel.h);
                chat = chat.child(self.voice_chat_panel(
                    absolute,
                    local,
                    panel.y > 0.0,
                    mobile,
                    window,
                    cx,
                ));
            }
        }
        root = root.child(
            div()
                .absolute()
                .left(px(l.chat.x))
                .top(px(l.chat.y))
                .w(px(l.chat.w))
                .h(px(l.chat.h))
                .child(chat),
        );
        if !mobile {
            root = self.render_workspace_chrome(root, &l, false, window, cx);
        }
        root.into_any_element()
    }

    fn render_workspace_chrome(
        &mut self,
        mut root: gpui::Div,
        l: &layout::Layout,
        mobile: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if mobile {
            root = root.child(self.render_mobile_bottom_bar(l.bottom, cx));
        }
        if l.is_channels_open() {
            let panel = if self.personal_mode {
                self.messages_panel(window, cx)
            } else {
                self.channels_panel(window, cx)
            };
            root = root.child(
                div()
                    .absolute()
                    .left(px(l.channels.x))
                    .top(px(l.channels.y))
                    .w(px(l.channels.w))
                    .h(px(l.channels.h))
                    .shadow_lg()
                    .child(panel),
            );
        }
        if !mobile && l.is_members_open() && !l.compact {
            root = self.render_members_drawer(root, l, window, cx);
        } else if mobile && l.is_members_open() {
            root = self.render_members_drawer(root, l, window, cx);
        }
        // Splitter handles sit 6 px before the panel edge with a 13 px hitbox.
        if l.is_channels_open() && !mobile {
            root = root.child(
                div()
                    .id("channel-splitter")
                    .absolute()
                    .left(px(l.channel_handle.x))
                    .top(px(l.channel_handle.y))
                    .w(px(l.channel_handle.w))
                    .h(px(l.channel_handle.h))
                    .cursor(gpui::CursorStyle::ResizeLeftRight)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|s, event: &gpui::MouseDownEvent, _, cx| {
                            let x: f32 = event.position.x.into();
                            s.drag = Some(SplitterDrag {
                                side: SplitterSide::Channels,
                                grab_offset: x - (layout::RAIL_WIDTH + s.shell.channel_width),
                                last_width: s.shell.channel_width,
                            });
                            cx.notify();
                        }),
                    ),
            );
        }
        root
    }

    fn render_members_drawer(
        &mut self,
        mut root: gpui::Div,
        l: &layout::Layout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if l.is_members_open() {
            root = root.child(
                div()
                    .absolute()
                    .left(px(l.members.x))
                    .top(px(l.members.y))
                    .w(px(l.members.w))
                    .h(px(l.members.h))
                    .child(self.members_panel(window, cx)),
            );
            root = root.child(
                div()
                    .id("members-splitter")
                    .absolute()
                    .left(px(l.member_handle.x))
                    .top(px(l.member_handle.y))
                    .w(px(l.member_handle.w))
                    .h(px(l.member_handle.h))
                    .cursor(gpui::CursorStyle::ResizeLeftRight)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|s, event: &gpui::MouseDownEvent, _, cx| {
                            let x: f32 = event.position.x.into();
                            s.drag = Some(SplitterDrag {
                                side: SplitterSide::Members,
                                grab_offset: x - (s.viewport.0 - s.shell.members_width),
                                last_width: s.shell.members_width,
                            });
                            cx.notify();
                        }),
                    ),
            );
        }
        root
    }
}

#[cfg(not(feature = "voxhold-media"))]
impl Voxhold {
    pub(super) fn voice_room_visible(&self) -> bool {
        false
    }

    pub(super) fn voice_chat_available(&self, _channel: i64) -> bool {
        false
    }

    pub(super) fn toggle_voice_chat(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    pub(super) fn fullscreen_player_open(&self, _cx: &gpui::App) -> bool {
        false
    }

    pub(super) fn screen_share_modal_open(&self, _cx: &gpui::App) -> bool {
        false
    }
}

#[cfg(test)]
#[path = "overlay_occlusion_tests.rs"]
mod overlay_occlusion_tests;
