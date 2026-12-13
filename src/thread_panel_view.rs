use super::*;

impl ThreadPanel {
    fn sync_list(&mut self) {
        let keys: Vec<(i64, i64, i64)> = self
            .messages
            .iter()
            .map(|m| (m.id, m.revision, m.reactions_revision))
            .collect();
        if keys == self.list_keys {
            return;
        }
        let prefix = self
            .list_keys
            .iter()
            .zip(&keys)
            .take_while(|(a, b)| a == b)
            .count();
        let suffix = self.list_keys[prefix..]
            .iter()
            .rev()
            .zip(keys[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        self.list.splice(
            prefix..self.list_keys.len() - suffix,
            keys.len() - prefix - suffix,
        );
        self.list_keys = keys;
        self.list_rows = Arc::new(self.messages.iter().cloned().map(Arc::new).collect());
    }
}

impl Render for ThreadPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette;
        self.sync_list();
        let root = self.root.clone();
        let summary = root
            .content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut panel = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(crate::ink(p.bg))
            .text_color(crate::ink(p.fg))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(18.))
                    .pt(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .child("Обсуждение"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(crate::ink(p.muted))
                                    .truncate()
                                    .child(format!("{} · {}", root.author.username, summary)),
                            ),
                    )
                    .child(
                        div()
                            .id("thread-close")
                            .cursor_pointer()
                            .text_size(px(12.))
                            .on_click(cx.listener(|s, _, _, cx| s.close(cx)))
                            .child("Закрыть"),
                    ),
            );
        if self.before.is_some() || self.anchored || !self.error.is_empty() {
            let mut bar = div().flex().items_center().gap_2().px(px(18.)).py(px(6.));
            if self.has_more {
                bar = bar.child(
                    div()
                        .id("thread-older")
                        .cursor_pointer()
                        .text_size(px(12.))
                        .text_color(crate::ink(p.muted))
                        .on_click(cx.listener(|s, _, _, cx| {
                            if let Some(before) = s.before {
                                s.load(before, cx);
                            }
                        }))
                        .child(if self.loading {
                            "Загрузка…"
                        } else {
                            "Предыдущие ответы"
                        }),
                );
            }
            if self.anchored {
                bar = bar.child(
                    div()
                        .id("thread-latest")
                        .cursor_pointer()
                        .text_size(px(12.))
                        .text_color(crate::ink(p.story_accent))
                        .on_click(cx.listener(|s, _, _, cx| s.load(0, cx)))
                        .child("К последним"),
                );
            }
            panel = panel.child(bar);
        }
        if !self.error.is_empty() {
            panel = panel.child(
                div()
                    .px(px(18.))
                    .text_size(px(12.))
                    .text_color(crate::ink(p.danger))
                    .child(self.error.clone()),
            );
        }
        let body: gpui::AnyElement =
            if self.messages.is_empty() && !self.loading && self.error.is_empty() {
                div()
                    .id("thread-history")
                    .flex_1()
                    .min_h(px(0.))
                    .px(px(18.))
                    .py(px(8.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(crate::ink(p.muted))
                            .child("Ответов пока нет"),
                    )
                    .into_any_element()
            } else {
                if let Some(id) = self.scroll_to.take() {
                    if let Some(index) = self.messages.iter().position(|message| message.id == id) {
                        self.list.scroll_to(gpui::ListOffset {
                            item_ix: index,
                            offset_in_item: px(0.),
                        });
                    }
                }
                let rows = self.list_rows.clone();
                let self_user_id = self.self_user_id;
                let weak = cx.entity().downgrade();
                div()
                    .id("thread-history")
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .py(px(8.))
                    .child(
                        list(self.list.clone(), move |index, _, _| {
                            let Some(message) = rows.get(index) else {
                                return div().into_any_element();
                            };
                            let id = message.id;
                            let own = self_user_id > 0 && message.author.user_id == self_user_id;
                            let quote = history::quote_labels(message);
                            let quote_target = crate::message_tools::quote_target(message);
                            let weak_quote = weak.clone();
                            let mut row = div()
                                .id(("thread-row", id as u64))
                                .px(px(18.))
                                .py(px(4.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .text_size(px(13.))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .child(message.author.username.clone())
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_weight(gpui::FontWeight::NORMAL)
                                                .text_color(crate::ink(p.muted))
                                                .child(history::format_time(message.created_at)),
                                        ),
                                );
                            if let Some(target) = quote_target {
                                row = row.child(
                                    div()
                                        .id(("thread-quote", id as u64))
                                        .cursor_pointer()
                                        .text_size(px(12.))
                                        .text_color(crate::ink(p.muted))
                                        .on_click(move |_, _, cx| {
                                            if let Some(view) = weak_quote.upgrade() {
                                                view.update(cx, |s, cx| s.jump_inside(target, cx));
                                            }
                                        })
                                        .child(format!("{}: {}", quote.0, quote.1)),
                                );
                            }
                            row = row.child(
                                div()
                                    .text_size(px(14.))
                                    .line_height(px(20.))
                                    .child(message.content.clone()),
                            );
                            for file in &message.attachments {
                                if file.deleted {
                                    continue;
                                }
                                row = row.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(crate::ink(p.muted))
                                        .child(format!("📎 {}", file.filename)),
                                );
                            }
                            if own {
                                row = row.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(crate::ink(p.muted))
                                        .child(format!("#{}", message.id)),
                                );
                            }
                            row.into_any_element()
                        })
                        .flex_1(),
                    )
                    .into_any_element()
            };
        panel = panel.child(body);
        if self.writable {
            let mut composer = div()
                .px(px(18.))
                .py(px(10.))
                .flex()
                .items_end()
                .gap_2()
                .key_context("ThreadComposer")
                .on_action(cx.listener(|s, _: &ThreadSend, window, cx| s.send(window, cx)));
            if !self.send_error.is_empty() {
                composer = composer.child(
                    div()
                        .text_size(px(12.))
                        .text_color(crate::ink(p.danger))
                        .child(self.send_error.clone()),
                );
            }
            composer = composer
                .child(
                    div()
                        .flex_1()
                        .min_h(px(44.))
                        .child(TextInput::new(&self.composer)),
                )
                .child(
                    div()
                        .id("thread-send")
                        .w(px(96.))
                        .h(px(38.))
                        .rounded(px(10.))
                        .bg(crate::ink(p.lime))
                        .hover(|s| s.bg(crate::ink(p.accent_button_hover)))
                        .text_color(crate::ink(p.accent_button_ink))
                        .font_weight(gpui::FontWeight::BOLD)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .on_click(cx.listener(|s, _, window, cx| s.send(window, cx)))
                        .child(if self.sending {
                            "Отправка…"
                        } else {
                            "Ответить"
                        }),
                );
            panel = panel.child(composer);
            if self.focus {
                self.focus = false;
                self.composer
                    .update(cx, |input, cx| input.focus(window, cx));
            }
        } else {
            panel = panel.child(
                div()
                    .px(px(18.))
                    .py(px(8.))
                    .text_size(px(13.))
                    .text_color(crate::ink(p.muted))
                    .child("Обсуждение доступно для чтения"),
            );
        }
        panel.into_any_element()
    }
}
