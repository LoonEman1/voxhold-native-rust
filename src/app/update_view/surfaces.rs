//! Additional update UI surfaces exposed for shell, settings, and auth integration.

use super::super::settings_view::ButtonKind;
use super::super::{SettingsAct, UpdateAction, *};
use super::changelog::render_changelog;
use super::{format_bytes, update_button};
use crate::update::{self, RetryKind, UpdatePhase};
use gpui::{AnyElement, ElementId};

impl Voxhold {
    /// Sleek header badge showing `"Обновление <ver>"` when `Ready` or
    /// `"<pct>%"` while downloading in the background, falling back to the
    /// standard update icon.
    pub(in crate::app) fn update_header_badge(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette;
        let current = update::current_version();
        let tooltip = self.update.phase.tooltip(&current);
        let hovered = self.update.hover;
        let tooltip_blocked = self.update_tooltip_blocked(cx);

        let badge = match &self.update.phase {
            UpdatePhase::Ready { version, .. } => Some((
                format!("Обновление {version}"),
                p.lime,
                p.accent_button_ink,
                p.lime,
                "icons/check.svg",
            )),
            UpdatePhase::Downloading {
                downloaded, total, ..
            } => Some((
                format!("{}%", update::percent(*downloaded, *total)),
                p.surface,
                p.fg,
                p.story_accent,
                "icons/down.svg",
            )),
            UpdatePhase::Preparing { .. } | UpdatePhase::Installing => Some((
                "Подготовка".to_string(),
                p.surface,
                p.muted,
                p.line,
                "icons/refresh.svg",
            )),
            _ => None,
        };

        let Some((label, bg_color, fg_color, border_color, icon_path)) = badge else {
            return self.update_icon(cx);
        };

        div()
            .id("update-header-badge")
            .debug_selector(|| "update-header-badge".into())
            .relative()
            .flex()
            .items_center()
            .gap(px(5.))
            .h(px(24.))
            .px(px(8.))
            .rounded_full()
            .bg(ink(bg_color))
            .border_1()
            .border_color(ink(border_color))
            .text_size(px(11.))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(ink(fg_color))
            .cursor_pointer()
            .on_hover(cx.listener(|view, hovered, _, cx| {
                if view.update.hover != *hovered {
                    view.update.hover = *hovered;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|view, _, _, cx| view.toggle_update_panel(cx)))
            .child(icon(icon_path, 12., ink(fg_color)))
            .child(label)
            .when(
                hovered && !self.update.panel_open && !tooltip_blocked,
                |element| {
                    element.child(gpui::deferred(
                        div()
                            .id("update-tooltip")
                            .debug_selector(|| "update-tooltip".into())
                            .absolute()
                            .top(px(28.))
                            .right(px(0.))
                            .w(px(220.))
                            .px(px(8.))
                            .py(px(5.))
                            .rounded(px(7.))
                            .bg(ink(p.surface))
                            .border_1()
                            .border_color(ink(p.line))
                            .text_size(px(12.))
                            .line_height(px(17.))
                            .text_color(ink(p.fg))
                            .child(tooltip),
                    ))
                },
            )
            .into_any_element()
    }

    /// Full-width Updates tab for the Settings modal: version status, background
    /// switches, action buttons, and full scrollable changelog.
    pub(in crate::app) fn render_settings_updates_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = self.palette;
        let current = update::current_version();
        let phase = self.update.phase.clone();
        let notes_snap = self.update.release_notes.clone();
        let auto_download = self.update.prefs.auto_download;
        let install_next = self.update.prefs.install_on_next_start;
        let cancelling = self.update.cancelling;
        let installed_notes = self.update.installed_notes.clone();

        let mut root = div()
            .id("settings-updates-tab")
            .debug_selector(|| "settings-updates-tab".into())
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .text_color(ink(p.fg));

        root = root.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(gpui::FontWeight::BOLD)
                        .child("Обновления"),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(ink(p.muted))
                        .child(format!(
                            "Установленная версия {current} · канал {}",
                            update::CHANNEL
                        )),
                ),
        );

        let mut status_card = div()
            .w_full()
            .p(px(14.))
            .rounded(px(10.))
            .bg(ink(p.surface))
            .border_1()
            .border_color(ink(p.line))
            .flex()
            .flex_col()
            .gap_2();

        match &phase {
            UpdatePhase::Idle => {
                status_card = status_card
                    .child(
                        div()
                            .text_size(px(13.))
                            .child("Проверка обновлений ещё не выполнялась."),
                    )
                    .child(self.settings_button(
                        ElementId::Name("settings-update-check".into()),
                        "Проверить обновления",
                        ButtonKind::Primary,
                        false,
                        false,
                        SettingsAct::Update(UpdateAction::Check),
                        window,
                        cx,
                    ));
            }
            UpdatePhase::Checking => {
                status_card = status_card
                    .child(div().text_size(px(13.)).child("Проверяем обновления…"))
                    .child(self.settings_button(
                        ElementId::Name("settings-update-check".into()),
                        "Проверяем…",
                        ButtonKind::Secondary,
                        false,
                        true,
                        SettingsAct::Update(UpdateAction::Check),
                        window,
                        cx,
                    ));
            }
            UpdatePhase::UpToDate => {
                status_card = status_card
                    .child(
                        div()
                            .text_size(px(13.))
                            .child("Установлена последняя версия."),
                    )
                    .child(self.settings_button(
                        ElementId::Name("settings-update-check".into()),
                        "Проверить снова",
                        ButtonKind::Secondary,
                        false,
                        false,
                        SettingsAct::Update(UpdateAction::Check),
                        window,
                        cx,
                    ));
            }
            UpdatePhase::Available { version, .. } => {
                status_card = status_card.child(
                    div()
                        .text_size(px(14.))
                        .font_weight(gpui::FontWeight::BOLD)
                        .child(format!("Доступна версия {version}")),
                );
                if let Some(line) = super::transfer_savings_line(notes_snap.as_ref()) {
                    status_card = status_card.child(
                        div()
                            .text_size(px(12.))
                            .text_color(ink(p.story_accent))
                            .child(line),
                    );
                }
                status_card = status_card.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(self.settings_button(
                            ElementId::Name("settings-update-download".into()),
                            "Скачать",
                            ButtonKind::Primary,
                            false,
                            false,
                            SettingsAct::Update(UpdateAction::Download),
                            window,
                            cx,
                        ))
                        .child(self.settings_button(
                            ElementId::Name("settings-update-skip".into()),
                            "Пропустить версию",
                            ButtonKind::Secondary,
                            false,
                            false,
                            SettingsAct::Update(UpdateAction::Skip),
                            window,
                            cx,
                        )),
                );
            }
            UpdatePhase::Downloading {
                version,
                downloaded,
                total,
            } => {
                let pct = update::percent(*downloaded, *total);
                status_card = status_card
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(format!("Загружаем {version}")),
                    )
                    .when_some(
                        super::transfer_savings_line(notes_snap.as_ref()),
                        |card, line| {
                            card.child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(ink(p.story_accent))
                                    .child(line),
                            )
                        },
                    )
                    .child(
                        div()
                            .h(px(6.))
                            .w_full()
                            .rounded_full()
                            .bg(ink(p.line))
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(ink(p.lime))
                                    .w(gpui::relative(f32::from(pct) / 100.0)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(ink(p.muted))
                            .child(format!(
                                "{pct}% · {} из {}",
                                format_bytes(*downloaded),
                                format_bytes(*total)
                            )),
                    )
                    .child(self.settings_button(
                        ElementId::Name("settings-update-cancel".into()),
                        if cancelling {
                            "Отмена…"
                        } else {
                            "Отмена"
                        },
                        ButtonKind::Secondary,
                        false,
                        cancelling,
                        SettingsAct::Update(UpdateAction::Cancel),
                        window,
                        cx,
                    ));
            }
            UpdatePhase::Preparing { version } => {
                status_card = status_card
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(format!("Готовим {version}")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(ink(p.muted))
                            .child("Проверяем и готовим обновление…"),
                    )
                    .child(self.settings_button(
                        ElementId::Name("settings-update-cancel".into()),
                        if cancelling {
                            "Отмена…"
                        } else {
                            "Отмена"
                        },
                        ButtonKind::Secondary,
                        false,
                        cancelling,
                        SettingsAct::Update(UpdateAction::Cancel),
                        window,
                        cx,
                    ));
            }
            UpdatePhase::Ready { version, .. } => {
                let confirming =
                    self.update.confirm_install && self.transmission_active_for_install(cx);
                let note = if confirming {
                    "Идёт звонок или трансляция. Нажмите ещё раз, чтобы перезапустить."
                } else {
                    update::ready_note(install_next, self.update.prefs.install_refused(version))
                };
                status_card = status_card
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(format!("Версия {version} готова к установке")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(ink(p.muted))
                            .child(note),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(self.settings_button(
                                ElementId::Name("settings-update-install".into()),
                                if confirming {
                                    "Подтвердить перезапуск"
                                } else {
                                    "Перезапустить и установить"
                                },
                                ButtonKind::Primary,
                                false,
                                false,
                                SettingsAct::Update(UpdateAction::Install),
                                window,
                                cx,
                            ))
                            .child(self.settings_button(
                                ElementId::Name("settings-update-skip".into()),
                                "Пропустить версию",
                                ButtonKind::Secondary,
                                false,
                                false,
                                SettingsAct::Update(UpdateAction::Skip),
                                window,
                                cx,
                            )),
                    );
            }
            UpdatePhase::Error { message, retry } => {
                let label = match retry {
                    RetryKind::Check => "Повторить проверку",
                    RetryKind::Download => "Повторить загрузку",
                    RetryKind::Install => "Повторить установку",
                };
                status_card = status_card
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(ink(p.danger))
                            .child(message.clone()),
                    )
                    .child(self.settings_button(
                        ElementId::Name("settings-update-retry".into()),
                        label,
                        ButtonKind::Primary,
                        false,
                        false,
                        SettingsAct::Update(UpdateAction::Retry),
                        window,
                        cx,
                    ));
            }
            UpdatePhase::Installing => {
                status_card =
                    status_card.child(div().text_size(px(13.)).child("Устанавливаем обновление…"));
            }
        }

        root = root.child(status_card);

        root = root.child(
            div()
                .w_full()
                .p(px(14.))
                .rounded(px(10.))
                .bg(ink(p.surface))
                .border_1()
                .border_color(ink(p.line))
                .flex()
                .flex_col()
                .gap_2()
                .child(self.settings_toggle(
                    ElementId::Name("settings-update-auto-download".into()),
                    "Скачивать обновления в фоне",
                    "",
                    auto_download,
                    false,
                    SettingsAct::Update(UpdateAction::ToggleAutoDownload),
                    window,
                    cx,
                ))
                .child(self.settings_toggle(
                    ElementId::Name("settings-update-install-next".into()),
                    "Устанавливать при следующем запуске",
                    "",
                    install_next,
                    false,
                    SettingsAct::Update(UpdateAction::ToggleInstallNext),
                    window,
                    cx,
                )),
        );

        let display_notes = match &phase {
            UpdatePhase::Available { version, notes } => Some((
                format!("Что нового в {version}"),
                notes_snap
                    .as_ref()
                    .map(|snap| snap.notes.as_str())
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or(notes.as_str()),
            )),
            UpdatePhase::Downloading { version, .. }
            | UpdatePhase::Preparing { version }
            | UpdatePhase::Ready { version, .. } => notes_snap
                .as_ref()
                .filter(|snap| !snap.notes.trim().is_empty())
                .map(|snap| (format!("Что нового в {version}"), snap.notes.as_str())),
            UpdatePhase::UpToDate | UpdatePhase::Idle => installed_notes
                .as_ref()
                .filter(|snap| !snap.notes.trim().is_empty())
                .map(|snap| {
                    (
                        format!("Что нового в версии {}", snap.version),
                        snap.notes.as_str(),
                    )
                }),
            _ => None,
        };

        if let Some((heading, raw_notes)) = display_notes {
            if !raw_notes.trim().is_empty() {
                root = root.child(
                    div()
                        .w_full()
                        .p(px(14.))
                        .rounded(px(10.))
                        .bg(ink(p.surface))
                        .border_1()
                        .border_color(ink(p.line))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(gpui::FontWeight::BOLD)
                                .child(heading),
                        )
                        .child(
                            div()
                                .id("settings-update-notes")
                                .debug_selector(|| "settings-update-notes".into())
                                .max_h(px(260.))
                                .overflow_y_scroll()
                                .child(render_changelog(raw_notes, p)),
                        ),
                );
            }
        }

        root.into_any_element()
    }

    /// Compact update banner for the login screen when an update is downloading,
    /// preparing, or ready to install.
    pub(in crate::app) fn render_auth_update_banner(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = self.palette;
        let content = match &self.update.phase {
            UpdatePhase::Downloading {
                version,
                downloaded,
                total,
            } => {
                let pct = update::percent(*downloaded, *total);
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(12.))
                    .text_color(ink(p.muted))
                    .child(format!("Загружаем обновление {version} · {pct}%"))
                    .into_any_element()
            }
            UpdatePhase::Preparing { version } => div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(12.))
                .text_color(ink(p.muted))
                .child(format!("Подготавливаем обновление {version}…"))
                .into_any_element(),
            UpdatePhase::Ready { version, .. } => div()
                .flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(ink(p.fg))
                        .child(format!("Обновление {version} готово")),
                )
                .child(update_button(
                    "auth-update-install",
                    "Перезапустить",
                    true,
                    true,
                    p,
                    cx,
                    |view, window, cx| view.install_ready(window, cx),
                ))
                .into_any_element(),
            UpdatePhase::Error {
                message,
                retry: RetryKind::Install,
            } => div()
                .flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(12.))
                        .text_color(ink(p.danger))
                        .child(message.clone()),
                )
                .child(update_button(
                    "auth-update-retry",
                    "Повторить",
                    true,
                    true,
                    p,
                    cx,
                    |view, window, cx| view.retry_update(window, cx),
                ))
                .into_any_element(),
            _ => return None,
        };

        Some(
            div()
                .id("auth-update-banner")
                .debug_selector(|| "auth-update-banner".into())
                .w_full()
                .px(px(12.))
                .py(px(8.))
                .rounded(px(9.))
                .bg(ink(p.surface))
                .border_1()
                .border_color(ink(p.line))
                .flex()
                .items_center()
                .gap_2()
                .child(content)
                .into_any_element(),
        )
    }

    pub(in crate::app) fn render_auth_update_banner_slot(
        &self,
        card_x: f32,
        card_bottom: f32,
        card_w: f32,
        vh: f32,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if card_bottom + 58.0 > vh {
            return None;
        }
        let banner = self.render_auth_update_banner(cx)?;
        Some(
            div()
                .absolute()
                .left(px(card_x))
                .top(px(card_bottom + 10.0))
                .w(px(card_w))
                .child(banner)
                .into_any_element(),
        )
    }
}
