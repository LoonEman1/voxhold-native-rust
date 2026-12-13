use super::*;

/// Cached workspace shell view (rail, channels, chat history/composer, members).
///
/// Mounted with `AnyView::cached` as a sibling of high-frequency voice/video
/// surfaces (`voice-room-pane`, `player_overlay`) so 60-120 FPS video/preview
/// and 20 Hz mic-meter repaints do not rebuild the entire chat tree.
pub(super) struct CachedWorkspaceShell {
    owner: gpui::WeakEntity<Voxhold>,
    _sub: gpui::Subscription,
}

impl CachedWorkspaceShell {
    pub(super) fn new(
        owner: gpui::WeakEntity<Voxhold>,
        owner_entity: &Entity<Voxhold>,
        cx: &mut Context<Self>,
    ) -> Self {
        let _sub = cx.observe(owner_entity, |_, _, cx| cx.notify());
        Self { owner, _sub }
    }
}

impl Render for CachedWorkspaceShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner) = self.owner.upgrade() else {
            return div().size_full().into_any_element();
        };
        owner.update(cx, |view, cx| view.render_cached_workspace(window, cx))
    }
}

impl Voxhold {
    pub(super) fn render_tray_error_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette;
        let text = self.tray_error_text().to_string();
        div()
            .id("tray-error")
            .debug_selector(|| "tray-error".into())
            .px(px(16.))
            .pb(px(6.))
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(12.))
            .text_color(ink(p.danger))
            .child(text)
            .child(
                div()
                    .id("tray-exit")
                    .debug_selector(|| "tray-exit".into())
                    .flex_none()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(ink(p.lime))
                    .cursor_pointer()
                    .on_click(cx.listener(|s, _, window, cx| s.quit_from_tray(window, cx)))
                    .child("Выйти из Voxhold"),
            )
            .into_any_element()
    }

    #[cfg(feature = "voxhold-media")]
    pub(super) fn render_fullscreen_tray_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette;
        div()
            .occlude()
            .absolute()
            .left(px(16.))
            .bottom(px(16.))
            .pt(px(6.))
            .rounded(px(8.))
            .bg(ink(p.surface))
            .border_1()
            .border_color(ink(p.danger))
            .shadow_lg()
            .child(self.render_tray_error_banner(cx))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_chat_header(
        &mut self,
        title: String,
        mobile: bool,
        show_labels: bool,
        voice_room: bool,
        room_chat: bool,
        personal_empty: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.palette;
        if personal_empty {
            return div()
                .h(px(if mobile { 58. } else { 67. }))
                .px(px(16.))
                .items_center()
                .bg(ink(p.surface))
                .border_b_1()
                .border_color(ink(p.line))
                .flex()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .when(mobile, |row| {
                            row.child(
                                div()
                                    .id("messages-toggle")
                                    .cursor_pointer()
                                    .text_color(ink(p.muted))
                                    .on_click(cx.listener(|s, _, _, cx| {
                                        s.show_channels = !s.show_channels;
                                        cx.notify();
                                    }))
                                    .child(icon("icons/menu.svg", 18., ink(p.muted))),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(gpui::FontWeight::BOLD)
                                .child(title),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(self.update_header_badge(cx))
                        .child(
                            div()
                                .id("messages-return")
                                .debug_selector(|| "messages-return".into())
                                .flex()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .text_size(px(13.))
                                .text_color(ink(p.muted))
                                .on_click(
                                    cx.listener(|s, _, window, cx| {
                                        s.return_to_channels(window, cx)
                                    }),
                                )
                                .child(icon("icons/hash.svg", 16., ink(p.muted)))
                                .child("К каналам"),
                        ),
                )
                .into_any_element();
        }
        div()
            .h(px(if mobile { 58. } else { 67. }))
            .px(px(16.))
            .items_center()
            .bg(ink(p.surface))
            .border_b_1()
            .border_color(ink(p.line))
            .flex()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when(mobile, |row| {
                        row.child(
                            div()
                                .id("channels-toggle")
                                .cursor_pointer()
                                .text_color(ink(p.muted))
                                .on_click(cx.listener(|s, _, _, cx| {
                                    s.show_channels = !s.show_channels;
                                    cx.notify();
                                }))
                                .child(icon("icons/menu.svg", 18., ink(p.muted))),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_size(px(13.))
                    .text_color(ink(p.muted))
                    .child(self.update_header_badge(cx))
                    .when(self.personal_mode, |row| {
                        row.child(
                            div()
                                .id("messages-return")
                                .debug_selector(|| "messages-return".into())
                                .flex()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .on_click(
                                    cx.listener(|s, _, window, cx| {
                                        s.return_to_channels(window, cx)
                                    }),
                                )
                                .child(icon("icons/hash.svg", 16., ink(p.muted)))
                                .when(show_labels, |button| button.child("К каналам")),
                        )
                    })
                    .when(
                        voice_room
                            && !self.access_pending
                            && self.voice_chat_available(self.channel),
                        |row| {
                            let color = if room_chat { p.fg } else { p.muted };
                            row.child(
                                div()
                                    .id("toggle-room-chat")
                                    .debug_selector(|| "toggle-room-chat".into())
                                    .px(px(7.))
                                    .py(px(4.))
                                    .rounded(px(7.))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .cursor_pointer()
                                    .bg(ink(if room_chat { p.selection } else { p.surface }))
                                    .text_color(ink(color))
                                    .on_click(cx.listener(|s, _, window, cx| {
                                        s.toggle_voice_chat(window, cx)
                                    }))
                                    .child(icon("icons/chat.svg", 16., ink(color)))
                                    .when(show_labels, |button| button.child("Чат")),
                            )
                        },
                    )
                    .when(!self.personal_mode, |row| {
                        row.child(
                            div()
                                .id("toggle-search")
                                .debug_selector(|| "toggle-search".into())
                                .flex()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .on_click(cx.listener(|s, _, window, cx| {
                                    s.open_search_popup(false, window, cx)
                                }))
                                .child(icon("icons/search.svg", 16., ink(p.muted)))
                                .when(show_labels, |button| button.child("Поиск")),
                        )
                    })
                    .when(
                        self.server != 0 && !self.personal_mode && self.conversation.is_none(),
                        |row| {
                            row.child(
                                div()
                                    .id("toggle-recordings")
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .cursor_pointer()
                                    .track_focus(&self.recordings_entry_focus)
                                    .tab_index(0)
                                    .on_click(cx.listener(|s, _, window, cx| {
                                        s.toggle_recordings("header", window, cx)
                                    }))
                                    .child(icon("icons/inbox.svg", 16., ink(p.muted)))
                                    .when(show_labels, |button| button.child("Записи")),
                            )
                        },
                    )
                    .when(!self.personal_mode && !self.conversation.is_some(), |row| {
                        row.child(
                            div()
                                .id("toggle-pins")
                                .flex()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .on_click(cx.listener(|s, _, window, cx| {
                                    s.open_search_popup(true, window, cx)
                                }))
                                .child(icon("icons/pin.svg", 16., ink(p.muted)))
                                .when(show_labels, |button| button.child("Закрепы")),
                        )
                    })
                    .when(!self.personal_mode, |row| {
                        row.child(
                            div()
                                .id("members-toggle")
                                .flex()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .on_click(cx.listener(|s, _, _, cx| {
                                    let open = !s.show_members;
                                    s.set_members_open(open, cx);
                                }))
                                .child(icon("icons/people.svg", 16., ink(p.muted)))
                                .when(show_labels, |button| button.child("Участники")),
                        )
                    })
                    .when(self.in_conversation(), |row| {
                        let note = self
                            .messaging
                            .notifications
                            .as_ref()
                            .filter(|note| note.id == self.channel);
                        let pending = note.is_some_and(|note| note.pending);
                        let error = note.map(|note| note.error.clone()).unwrap_or_default();
                        let muted = note
                            .map(|note| note.muted)
                            .or_else(|| self.conversation.as_ref().map(|row| row.muted))
                            .unwrap_or(false);
                        let label = if pending {
                            "…"
                        } else if muted {
                            "Без звука"
                        } else {
                            "Уведомления"
                        };
                        row.child(
                            div()
                                .id("conversation-mute")
                                .debug_selector(|| "conversation-mute".into())
                                .flex()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .when(pending, |button| button.opacity(0.55))
                                .on_click(
                                    cx.listener(|s, _, _, cx| s.activate_conversation_mute(cx)),
                                )
                                .child(icon("icons/bell.svg", 16., ink(p.muted)))
                                .when(show_labels, |button| button.child(label))
                                .when(!error.is_empty(), |button| {
                                    button.child(
                                        div()
                                            .id("conversation-mute-error")
                                            .debug_selector(|| "conversation-mute-error".into())
                                            .max_w(px(180.))
                                            .truncate()
                                            .text_size(px(10.))
                                            .text_color(ink(p.danger))
                                            .child(error.clone()),
                                    )
                                }),
                        )
                        .when(
                            // W08a scope: only a group offers "leave"; the
                            // direct-chat action stays outside this stage.
                            self.conversation.as_ref().is_some_and(|chat| !chat.direct),
                            |row| {
                                row.child(
                                    div()
                                        .id("conversation-leave")
                                        .debug_selector(|| "conversation-leave".into())
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .cursor_pointer()
                                        .text_color(ink(p.danger))
                                        .on_click(cx.listener(|s, _, _, cx| {
                                            s.request_leave_conversation(cx)
                                        }))
                                        .child("Покинуть беседу"),
                                )
                            },
                        )
                    }),
            )
            .into_any_element()
    }

    pub(super) fn render_mobile_bottom_bar(
        &mut self,
        bottom: layout::Rect,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.palette;
        div()
            .absolute()
            .left(px(bottom.x))
            .top(px(bottom.y))
            .w(px(bottom.w))
            .h(px(bottom.h))
            .bg(ink(p.surface))
            .border_t_1()
            .border_color(ink(p.line))
            .flex()
            .text_size(px(12.))
            .text_color(ink(p.muted))
            .when(!self.personal_mode, |row| {
                row.child(
                    div()
                        .id("bottom-channels")
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_click(cx.listener(|s, _, _, cx| {
                            s.show_channels = !s.show_channels;
                            cx.notify();
                        }))
                        .child("Каналы"),
                )
            })
            .child(
                div()
                    .id("bottom-messages")
                    .debug_selector(|| "bottom-messages".into())
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(|s, _, window, cx| {
                        if s.personal_mode {
                            s.return_to_channels(window, cx);
                        } else {
                            // The rail, including its personal entry, is
                            // hidden at this width; this bar is the only
                            // way into "Сообщения".
                            s.enter_personal_mode(window, cx);
                            s.show_channels = true;
                            cx.notify();
                        }
                    }))
                    .child(if self.personal_mode {
                        "К каналам"
                    } else {
                        "Сообщения"
                    }),
            )
            .when(!self.personal_mode, |row| {
                row.child(
                    div()
                        .id("bottom-members")
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_click(cx.listener(|s, _, _, cx| {
                            let open = !s.show_members;
                            s.set_members_open(open, cx);
                        }))
                        .child("Участники"),
                )
            })
            .child(
                div()
                    .id("bottom-settings")
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .track_focus(&self.settings_entry_focus)
                    .tab_index(0)
                    .on_click(cx.listener(|s, _, window, cx| {
                        let focus = s.settings_entry_focus.clone();
                        s.open_settings(SettingsKind::Personal, focus, window, cx);
                    }))
                    .child("Настройки"),
            )
            .child(
                div()
                    .id("bottom-logout")
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(|s, _, w, cx| s.logout(w, cx)))
                    .child("Выйти"),
            )
            .into_any_element()
    }

    pub(super) fn render_workspace_overlays(
        &mut self,
        mut root: gpui::Div,
        l: &layout::Layout,
        mobile: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        self.ensure_viewer_scale(window, cx);
        let popup_open = self.show_search
            || self.update.panel_open
            || (!mobile && self.show_servers)
            || self.message_menu.is_some()
            || self.member_menu.is_some()
            || self.channel_menu.is_some()
            || self.forward.is_some();
        if popup_open {
            root = root.child(
                div()
                    .id("overlay-backdrop")
                    .debug_selector(|| "overlay-backdrop".into())
                    .occlude()
                    .absolute()
                    .size_full()
                    .on_mouse_move(cx.listener(|s, event: &gpui::MouseMoveEvent, window, cx| {
                        s.slider_pointer_moved(event, window, cx)
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|s, _, _, _| s.end_slider_drag()),
                    )
                    .on_click(cx.listener(|s, _, _, cx| {
                        s.show_servers = false;
                        s.dismiss_overlays(cx);
                        #[cfg(feature = "voxhold-media")]
                        s.sync_push_to_talk_block(cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|s, _, _, cx| {
                            s.show_servers = false;
                            s.end_slider_drag();
                            s.dismiss_overlays(cx);
                            #[cfg(feature = "voxhold-media")]
                            s.sync_push_to_talk_block(cx);
                        }),
                    ),
            );
        }
        // The popup sits above the backdrop so a click inside it is not a
        // dismiss, and below the modal layers that follow.
        if !mobile && self.show_servers {
            root = root.child(self.server_picker(cx));
        }
        if self.update.panel_open {
            root = root.child(self.update_panel(l.chat, mobile, cx));
        }
        if let Some(overlay) = self.search_overlay(cx) {
            root = root.child(overlay);
        }
        if let Some(overlay) = self.forward_overlay(cx) {
            root = root.child(overlay);
        }
        if let Some(overlay) = self.message_menu_overlay(window, cx) {
            root = root.child(overlay);
        }
        if let Some(overlay) = self.member_menu_overlay(window, cx) {
            root = root.child(overlay);
        }
        if let Some(overlay) = self.channel_menu_overlay(cx) {
            root = root.child(overlay);
        }
        if let Some(notice) = self.notice_overlay() {
            root = root.child(notice);
        }
        if let Some(layer) = self.settings_overlay(window, cx) {
            root = root.child(layer);
        }
        if let Some(layer) = self.recordings_overlay(window, cx) {
            root = root.child(layer);
        }
        #[cfg(feature = "voxhold-media")]
        if let Some(voice) = self.voice.clone() {
            if let Some(overlay) =
                voice.update(cx, |panel, cx| panel.screen_share_overlay(window, cx))
            {
                root = root.child(overlay);
            }
        }
        if let Some(layer) = self.viewer_layer(window, cx) {
            root = root.child(layer);
        }
        if matches!(self.update.phase, crate::update::UpdatePhase::Installing) {
            root = root.child(self.update_install_overlay());
        }
        root
    }
}
