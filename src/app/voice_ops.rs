//! Voice room lifecycle at the application level: confirmed room access,
//! remote rosters, the panel entity and its dock, and the keyboard binding
//! between the app and the panel.
//!
//! Viewing a room and being in a call are separate. Selecting another channel
//! never ends the call; only an explicit leave, logout, lost access or a
//! revoked session does.

#[cfg(feature = "voxhold-media")]
use super::*;
#[cfg(feature = "voxhold-media")]
use crate::voice_panel::RoomAccess;
#[cfg(feature = "voxhold-media")]
use crate::voice_room::{Hotkey, PlayerKey};
#[cfg(feature = "voxhold-media")]
use gpui::{prelude::*, px, rgb};
#[cfg(feature = "voxhold-media")]
use std::collections::HashMap;

#[cfg(feature = "voxhold-media")]
impl Voxhold {
    /// Confirmed access for every voice channel of the selected server. Only
    /// readable channels without an E2EE requirement can be joined.
    pub(super) fn voice_access(&self) -> HashMap<i64, RoomAccess> {
        self.channels
            .iter()
            .filter(|channel| channel.kind == "voice")
            .map(|channel| {
                (
                    channel.id,
                    RoomAccess {
                        name: channel.name.clone(),
                        readable: channel.readable() && !channel.e2ee_required,
                        e2ee: channel.e2ee_required,
                    },
                )
            })
            .collect()
    }

    /// Permission Stream of the displayed room, confirmed by the channel list.
    /// The panel enables «Экран» only when this and the join/slot checks pass.
    fn stream_permission(&self, channel: i64) -> bool {
        self.channels.iter().any(|item| {
            item.id == channel
                && item.kind == "voice"
                && item.permissions & crate::settings::PERMISSION_STREAM != 0
        })
    }

    /// Confirmed `Stream` permission of every voice channel of this server.
    /// The PiP settings of an own publication use the entry of its owner room,
    /// so a channel that only lacks `Stream` cannot lock the live stream.
    fn stream_permissions(&self) -> HashMap<i64, bool> {
        self.channels
            .iter()
            .filter(|channel| channel.kind == "voice")
            .map(|channel| {
                (
                    channel.id,
                    channel.permissions & crate::settings::PERMISSION_STREAM != 0,
                )
            })
            .collect()
    }

    /// Snapshot data is only shown for rooms the confirmed channel list still
    /// allows. While an ACL reload is in flight the server's data is hidden;
    /// other servers keep their cache until they become current.
    pub(super) fn voice_channel_visible(&self, server: i64, channel: i64) -> bool {
        if server <= 0 || channel <= 0 {
            return false;
        }
        if self.voice_unconfirmed.contains(&server) {
            return false;
        }
        if server != self.server && self.server != 0 {
            return true;
        }
        // The account snapshot may arrive before the channel list; keep the
        // already-filtered events until the authoritative list prunes them.
        if self.channels.is_empty() {
            return true;
        }
        self.channels
            .iter()
            .any(|item| item.id == channel && item.kind == "voice" && item.readable())
    }

    pub(super) fn voice_roster(
        &self,
        server: i64,
        channel: i64,
    ) -> Vec<voxhold_media::controller::Participant> {
        if !self.voice_channel_visible(server, channel) {
            return Vec::new();
        }
        self.voice_rooms
            .get(&(server, channel))
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn voice_stream_list(
        &self,
        server: i64,
        channel: i64,
    ) -> Vec<voxhold_media::controller::Publication> {
        if !self.voice_channel_visible(server, channel) {
            return Vec::new();
        }
        self.voice_streams
            .get(&(server, channel))
            .cloned()
            .unwrap_or_default()
    }

    /// Badge count from the confirmed roster of a visible room.
    pub(super) fn voice_count(&self, channel: i64) -> usize {
        self.voice_roster(self.server, channel).len()
    }

    #[cfg(test)]
    pub(super) fn voice_has_stream(&self, channel: i64) -> bool {
        !self.voice_stream_list(self.server, channel).is_empty()
    }

    pub(super) fn watch_sidebar_stream(
        &mut self,
        channel: i64,
        publication: &voxhold_media::controller::Publication,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self
            .voice_stream_list(self.server, channel)
            .into_iter()
            .find(|item| item.publisher_connection_id == publication.publisher_connection_id)
        else {
            return;
        };
        if self.channel != channel {
            self.select_channel(channel, window, cx);
        }
        if self.voice_room_visible()
            && self.channel == channel
            && current.publisher_user_id != self.self_user_id
        {
            if let Some(panel) = &self.voice {
                panel.update(cx, |panel, cx| {
                    panel.watch_from_sidebar(current, window, cx)
                });
            }
        }
    }

    /// Display a voice channel's room. The call panel entity is reused so the
    /// active call survives navigation; only the room shown changes.
    pub(super) fn open_voice_room(
        &mut self,
        channel: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let rooms = self.voice_access();
        let members: HashMap<i64, String> = self
            .members
            .iter()
            .map(|member| (member.user_id, member.username.clone()))
            .collect();
        let roster = self.voice_roster(self.server, channel);
        let streams = self.voice_stream_list(self.server, channel);
        let prefs = self.voice_settings.prefs.clone();
        let can_stream = self.stream_permission(channel);
        let permissions = self.stream_permissions();
        if let Some(panel) = &self.voice {
            let self_user = self.self_user_id;
            let palette = self.palette;
            panel.update(cx, |panel, cx| {
                panel.set_access_confirmed(!self.voice_unconfirmed.contains(&self.server));
                panel.set_rooms(rooms);
                panel.set_self_user(self_user);
                panel.set_members(members);
                panel.set_room_state(channel, roster, streams);
                panel.set_stream_permissions(permissions);
                panel.set_stream_permission(can_stream);
                panel.apply_voice_prefs(
                    Some(prefs.input.clone()),
                    Some(prefs.output.clone()),
                    prefs.bitrate as u32,
                    prefs.input_volume,
                    prefs.output_volume,
                    &prefs.noise_mode,
                    prefs.noise_gate,
                    prefs.echo_cancellation,
                    prefs.auto_gain,
                    prefs.user_volumes.clone(),
                );
                panel.set_palette(palette);
                cx.notify();
            });
        } else {
            let self_user = self.self_user_id;
            let access_confirmed = !self.voice_unconfirmed.contains(&self.server);
            let push_to_talk = prefs.input_mode == "push_to_talk";
            let palette = self.palette;
            let panel = cx.new(|cx| {
                let mut panel = voice_panel::VoicePanel::new(
                    client,
                    self.server,
                    channel,
                    push_to_talk,
                    window,
                    cx,
                );
                panel.set_stream_preferences(self.stream_preferences.clone());
                panel.set_access_confirmed(access_confirmed);
                panel.set_rooms(rooms);
                panel.set_self_user(self_user);
                panel.set_members(members);
                panel.set_room_state(channel, roster, streams);
                panel.set_stream_permissions(permissions);
                panel.set_stream_permission(can_stream);
                panel.apply_voice_prefs(
                    Some(prefs.input.clone()),
                    Some(prefs.output.clone()),
                    prefs.bitrate as u32,
                    prefs.input_volume,
                    prefs.output_volume,
                    &prefs.noise_mode,
                    prefs.noise_gate,
                    prefs.echo_cancellation,
                    prefs.auto_gain,
                    prefs.user_volumes.clone(),
                );
                panel.set_palette(palette);
                panel
            });
            let weak_view = cx.entity().downgrade();
            let recordings_live = self.recordings_live.clone();
            let recordings_view = weak_view.clone();
            panel.update(cx, |panel, _| {
                panel.set_recordings_live(recordings_live);
                panel.set_recordings_handler(Box::new(move |window, cx| {
                    let Some(_view) = recordings_view.upgrade() else {
                        return;
                    };
                    let weak = recordings_view.clone();
                    window.defer(cx, move |window, cx| {
                        if let Some(view) = weak.upgrade() {
                            view.update(cx, |view, cx| view.toggle_recordings("voice", window, cx));
                        }
                    });
                }));
                let speaking_view = weak_view.clone();
                panel.set_speaking_handler(Box::new(move |cx| {
                    let weak = speaking_view.clone();
                    if weak.upgrade().is_none() {
                        return;
                    }
                    cx.defer(move |cx| {
                        if let Some(view) = weak.upgrade() {
                            view.update(cx, |_, cx| cx.notify());
                        }
                    });
                }));
            });
            cx.subscribe(
                &panel,
                |view, _, event: &voice_panel::ParticipantClick, cx| {
                    if event.menu {
                        view.open_voice_member_menu(event.user_id, event.position, cx);
                    } else {
                        view.open_member_profile(event.user_id, event.position, cx);
                    }
                },
            )
            .detach();
            cx.observe(&panel, |view, _, cx| {
                view.sync_update_download_throttle(cx);
                cx.notify();
            })
            .detach();
            self.voice = Some(panel);
            self.install_voice_call_handler(cx);
        }
        self.voice_room = channel;
        if let Some(panel) = &self.voice {
            let focus = panel.read(cx).focus_handle();
            window.focus(&focus);
        }
        cx.notify();
    }

    /// Install the one deferred parent update a panel transition triggers. It
    /// drains recorded cues (so an unmounted room still plays them) and keeps
    /// the power poll in sync without borrowing the parent re-entrantly.
    pub(super) fn install_voice_call_handler(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = self.voice.clone() else {
            return;
        };
        let weak_view = cx.entity().downgrade();
        panel.update(cx, |panel, _| {
            panel.set_call_handler(Box::new(move |cx: &mut gpui::App| {
                let weak = weak_view.clone();
                cx.defer(move |cx| {
                    if let Some(view) = weak.upgrade() {
                        view.update(cx, |view, cx| {
                            view.drain_voice_cues(cx);
                            view.update_power_poll(cx);
                            view.sync_update_download_throttle(cx);
                        });
                    }
                });
            }));
        });
    }

    /// Push a roster and fresh room access into the panel. Called after
    /// `voice.*` events and channel reloads.
    pub(super) fn sync_voice_panel(&mut self, cx: &mut Context<Self>) {
        // Keep caches for other servers, but drop every room this client can
        // no longer read after the authoritative channel list arrived.
        let allowed: std::collections::HashSet<(i64, i64)> = self
            .voice_rooms
            .keys()
            .chain(self.voice_streams.keys())
            .copied()
            .filter(|(server, channel)| {
                // An unconfirmed server is hidden, not deleted: its fresh
                // channel list decides later whether the room still exists.
                self.voice_unconfirmed.contains(server)
                    || self.voice_channel_visible(*server, *channel)
            })
            .collect();
        self.voice_rooms.retain(|key, _| allowed.contains(key));
        self.voice_streams.retain(|key, _| allowed.contains(key));
        let Some(panel) = &self.voice else {
            return;
        };
        let rooms = self.voice_access();
        let members: HashMap<i64, String> = self
            .members
            .iter()
            .map(|member| (member.user_id, member.username.clone()))
            .collect();
        let room = panel.read(cx).room();
        let roster = self.voice_roster(self.server, room);
        let streams = self.voice_stream_list(self.server, room);
        let self_user = self.self_user_id;
        let access_confirmed = !self.voice_unconfirmed.contains(&self.server);
        let palette = self.palette;
        let can_stream = self.stream_permission(room);
        let permissions = self.stream_permissions();
        panel.update(cx, |panel, cx| {
            panel.set_access_confirmed(access_confirmed);
            panel.set_rooms(rooms);
            panel.set_self_user(self_user);
            panel.set_members(members);
            panel.set_room_state(room, roster, streams);
            panel.set_stream_permissions(permissions);
            panel.set_stream_permission(can_stream);
            panel.set_palette(palette);
            cx.notify();
        });
    }

    /// Play the cues the panel recorded since the last drain. The panel owns
    /// only the transition decision; the saved preferences and the single WinMM
    /// player live here, so there is one persistence path and one audio path.
    pub(super) fn drain_voice_cues(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = self.voice.clone() else {
            return;
        };
        let cues = panel.update(cx, |panel, _| panel.take_cues());
        if cues.is_empty() {
            return;
        }
        let (sounds, volume, output) = {
            let prefs = &self.voice_settings.prefs;
            (prefs.sounds, prefs.sound_volume, prefs.output.clone())
        };
        // The checkbox and a zero slider silence the player before any device
        // work; the drained list is dropped instead of accumulating.
        if !sounds || volume <= 0 {
            return;
        }
        for cue in cues {
            self.play_voice_cue(cue, volume, &output);
        }
    }

    /// Convert the pure frontend spec into the media cue description. The
    /// device is resolved on the cue worker; an unavailable selection is silent.
    /// Tests capture the same output id and volume inside this handoff, so they
    /// exercise the saved preference path without opening a device.
    fn play_voice_cue(&mut self, cue: crate::ui_sounds::VoiceCue, volume: i64, output: &str) {
        #[cfg(test)]
        self.voice_cue_calls.push(CueCall {
            cue,
            volume,
            output: output.to_owned(),
        });
        #[cfg(not(test))]
        {
            let spec = cue.spec();
            self.voice_cue_player.play(
                voxhold_media::preview::CueSpec {
                    gain: spec.gain,
                    tones: spec
                        .tones
                        .iter()
                        .map(|tone| voxhold_media::preview::CueTone {
                            frequency: tone.frequency,
                            at: tone.at,
                            duration: tone.duration,
                        })
                        .collect(),
                },
                volume,
                output,
            );
        }
    }

    /// Mirror the call channel and drop calls whose access was revoked. A
    /// channel deleted, made unreadable or switched to E2EE ends the media
    /// session before the stale lease can keep audio or video.
    pub(super) fn refresh_voice_call(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Leave cues are recorded even when the call channel is already zero,
        // so the drain must happen before the early return.
        self.drain_voice_cues(cx);
        let Some(panel) = self.voice.clone() else {
            self.voice_channel = 0;
            return;
        };
        let call = panel.read(cx).call_channel();
        self.voice_channel = call;
        if call == 0 {
            return;
        }
        let accessible = self.channels.iter().any(|channel| {
            channel.id == call
                && channel.kind == "voice"
                && channel.readable()
                && !channel.e2ee_required
        });
        if self.server != 0 && !accessible {
            panel.update(cx, |panel, cx| panel.abandon(window, cx));
            self.voice_channel = 0;
        }
    }

    /// End the call and drop the room entity on logout, server switch or a
    /// lost session.
    pub(super) fn abandon_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(panel) = self.voice.take() {
            panel.update(cx, |panel, cx| {
                panel.set_push_to_talk_blocked(false);
                panel.leave_in_window(window, cx);
            });
        }
        self.voice_channel = 0;
        self.voice_room = 0;
        self.sync_update_download_throttle(cx);
    }

    /// Sidebar dock for the whole call. It sits under the channel list even
    /// while the active voice room is open; only the end of the call hides it.
    /// On mobile/narrow layouts the channel panel is a closed overlay, so the
    /// dock stays the overlay's surface: it is painted only while that panel
    /// is open, and the central room controls remain the call surface. The
    /// flag is reset by the shell each frame so a closed overlay cannot keep
    /// dock handles in the Tab ring.
    pub(super) fn voice_dock_visible(&self, cx: &gpui::App) -> bool {
        self.voice
            .as_ref()
            .is_some_and(|panel| panel.read(cx).call_channel() != 0)
    }

    /// Compact 98 px dock under the channel list: call status, room name and
    /// the three web `VoiceDock` actions (microphone, sound, leave).
    pub(super) fn voice_dock(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let voice = self.voice.clone()?;
        if !self.voice_dock_visible(cx) {
            if let Some(panel) = &self.voice {
                panel.update(cx, |panel, _| panel.set_dock_visible(false));
            }
            return None;
        }
        let panel = voice.read(cx);
        let (status, tone) = crate::voice_room::dock_status(panel.phase());
        let name = self
            .channels
            .iter()
            .find(|channel| channel.id == panel.call_channel())
            .map(|channel| channel.name.clone())
            .unwrap_or_default();
        let dock_actions = crate::voice_room::DOCK_ACTIONS;
        let focuses: Vec<_> = (0..dock_actions.len())
            .map(|index| panel.dock_focus(index))
            .collect();
        let icons: Vec<_> = dock_actions
            .iter()
            .map(|id| panel.action_icon_for(id))
            .collect();
        let active: Vec<_> = dock_actions
            .iter()
            .map(|id| panel.action_active_flag(id))
            .collect();
        voice.update(cx, |panel, _| panel.set_dock_visible(true));
        let colors = crate::voice_panel::VoiceColors::resolve(self.palette);
        let color = match tone {
            crate::voice_room::Tone::Lime => colors.accent_text,
            crate::voice_room::Tone::Danger => colors.danger,
            crate::voice_room::Tone::Muted => colors.muted,
        };
        let mut actions = div()
            .h(px(crate::voice_room::DOCK_BUTTON_HEIGHT))
            .flex()
            .gap(px(crate::voice_room::DOCK_BUTTON_GAP));
        for (index, id) in dock_actions.into_iter().enumerate() {
            let icon_color = if active[index] {
                colors.danger
            } else {
                colors.muted
            };
            actions = actions.child(
                div()
                    .id(("voice-dock-action", index))
                    .debug_selector(move || format!("voice-dock-action-{id}").into())
                    .h_full()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .bg(rgb(if active[index] {
                        colors.danger_bg
                    } else {
                        colors.surface
                    }))
                    .border_1()
                    .border_color(rgb(if active[index] {
                        colors.danger
                    } else {
                        colors.line
                    }))
                    .track_focus(&focuses[index])
                    .child(super::ui::icon(icons[index], 16., rgb(icon_color)))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        let Some(voice) = &view.voice else {
                            return;
                        };
                        voice.update(cx, |panel, cx| match id {
                            "voice-mic" => panel.mute(cx),
                            "voice-deaf" => panel.deafen(cx),
                            _ => panel.leave_in_window(window, cx),
                        });
                        view.refresh_voice_call(window, cx);
                    })),
            );
        }
        let mut dock = div()
            .id("voice-dock")
            .debug_selector(|| "voice-dock".into())
            .key_context("VoiceRoom")
            .h(px(crate::voice_room::DOCK_HEIGHT))
            .w_full()
            .bg(rgb(crate::theme::workspace_color(
                self.palette.light,
                0x1a1a17,
            )))
            .border_t_1()
            .border_color(rgb(colors.line))
            .px(px(10.))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(24.))
                    .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(rgb(color)))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(rgb(color))
                            .child(status),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(20.))
                    .child(super::ui::icon("icons/volume.svg", 12., rgb(colors.muted)))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(colors.muted))
                            .truncate()
                            .child(name),
                    ),
            )
            .child(div().h(px(7.)))
            .child(actions);
        if let Some(record) = self.recordings_live.borrow().clone() {
            dock = dock.child(
                div()
                    .text_size(px(10.))
                    .text_color(rgb(colors.danger))
                    .truncate()
                    .child(format!("Идёт запись · {record}")),
            );
        }
        Some(dock.into_any_element())
    }

    pub(super) fn voice_room_visible(&self) -> bool {
        self.conversation.is_none()
            && self.voice_room != 0
            && self.channel == self.voice_room
            && self
                .channels
                .iter()
                .any(|channel| channel.id == self.voice_room && channel.kind == "voice")
    }

    pub(super) fn fullscreen_player_open(&self, cx: &gpui::App) -> bool {
        self.voice
            .as_ref()
            .is_some_and(|panel| panel.read(cx).fullscreen_player_active())
    }

    pub(super) fn screen_share_modal_open(&self, cx: &gpui::App) -> bool {
        self.voice
            .as_ref()
            .is_some_and(|panel| panel.read(cx).screen_share_open())
    }

    /// True when a modal or the image viewer owns the keyboard, so a PTT press
    /// must not open the microphone. The screen picker lives inside the panel,
    /// so it is asked there too.
    pub(super) fn voice_keyboard_blocked(&self, cx: &gpui::App) -> bool {
        let fullscreen = self.fullscreen_player_open(cx);
        self.active_settings.is_some()
            || self.recordings_dialog.is_some()
            || self.media.viewer.is_some()
            || self.forward.is_some()
            || (!fullscreen && (self.editing.is_some() || self.confirm_delete.is_some()))
            || self.show_search
            || self.update.panel_open
            || (self.show_servers && self.viewport.0 > layout::MOBILE_MAX_WIDTH)
            || matches!(self.update.phase, crate::update::UpdatePhase::Installing)
            || self.message_menu.is_some()
            || self.member_menu.is_some()
            || self.channel_menu.is_some()
            || self.screen_share_modal_open(cx)
    }

    pub(super) fn sync_push_to_talk_block(&self, cx: &mut Context<Self>) {
        let blocked = self.voice_keyboard_blocked(cx);
        if let Some(panel) = &self.voice {
            let current = panel.read(cx).push_to_talk_blocked();
            if current != blocked {
                panel.update(cx, |panel, _| panel.set_push_to_talk_blocked(blocked));
            }
        }
    }

    /// Keyboard routing for the open screen picker. It runs before the shell's
    /// own Escape handling, so Escape after Start stops the committed attempt
    /// instead of only closing the dialog.
    pub(super) fn screen_picker_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = self.voice.clone() else {
            return false;
        };
        if !panel.read(cx).screen_share_open() {
            return false;
        }
        let key = event.keystroke.key.to_lowercase();
        if !matches!(key.as_str(), "escape" | "tab" | "enter" | "space") {
            return false;
        }
        let shift = event.keystroke.modifiers.shift;
        panel.update(cx, |panel, cx| {
            panel.screen_share_key(&key, shift, window, cx)
        })
    }

    /// Keyboard routing for the voice surfaces. Returns whether the event was
    /// consumed. Go order: mute/deafen, then push-to-talk press.
    pub(super) fn voice_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = self.voice.clone() else {
            return false;
        };
        let key = event.keystroke.key.to_lowercase();
        let modifiers = event.keystroke.modifiers;
        let prefs = self.voice_settings.prefs.clone();
        self.sync_push_to_talk_block(cx);
        let blocked = self.voice_keyboard_blocked(cx);
        if key == "escape" {
            if panel.update(cx, |panel, _| panel.player_escape(window)) {
                return true;
            }
            // The compact viewer panel is the top layer under a modal; a
            // settings/recordings dialog (blocked) keeps its own Escape.
            if !blocked && panel.update(cx, |panel, cx| panel.pip_escape(window, cx)) {
                return true;
            }
        }
        if blocked {
            return false;
        }
        // Typing in the composer must not mute, deafen or open the microphone.
        // The frontend blocks every voice shortcut on an editable target; this
        // build has no other text input inside the room.
        if self.voice_typing(window, cx) {
            return false;
        }
        if !panel.read(cx).call_active() {
            return false;
        }
        // A focused PiP action owns Enter/Space; PTT keys keep their path when
        // no PiP control has focus.
        if panel.update(cx, |panel, cx| panel.pip_key_down(&key, window, cx)) {
            return true;
        }
        if prefs.input_mode == "push_to_talk" {
            let hotkey = Hotkey::parse(&prefs.push_to_talk);
            if hotkey.matches(
                &key,
                modifiers.control,
                modifiers.shift,
                modifiers.alt,
                modifiers.platform,
            ) {
                // Windows sets `is_held` on an auto-repeat. Only a fresh press
                // may open the hold; the repeat is consumed but ignored.
                if !event.is_held {
                    panel.update(cx, |panel, cx| {
                        panel.activate_push_to_talk(hotkey.clone());
                        cx.notify();
                    });
                }
                return true;
            }
        }
        if Hotkey::parse(&prefs.mute).matches(
            &key,
            modifiers.control,
            modifiers.shift,
            modifiers.alt,
            modifiers.platform,
        ) {
            panel.update(cx, |panel, cx| panel.mute(cx));
            self.drain_voice_cues(cx);
            return true;
        }
        if Hotkey::parse(&prefs.deafen).matches(
            &key,
            modifiers.control,
            modifiers.shift,
            modifiers.alt,
            modifiers.platform,
        ) {
            panel.update(cx, |panel, cx| panel.deafen(cx));
            self.drain_voice_cues(cx);
            return true;
        }
        let fullscreen = panel.read(cx).player_fullscreen();
        let fullscreen_focused = panel.read(cx).player_fullscreen_focused(window);
        match crate::voice_room::player_key(
            &key,
            modifiers.control,
            modifiers.shift,
            modifiers.alt,
            modifiers.platform,
            fullscreen,
            fullscreen_focused,
        ) {
            PlayerKey::ExitFullscreen => {
                panel.update(cx, |panel, _| {
                    panel.player_escape(window);
                });
                return true;
            }
            PlayerKey::ToggleFullscreen => {
                panel.update(cx, |panel, _| panel.player_key_f(window));
                return true;
            }
            PlayerKey::Ignore => {}
        }
        false
    }

    pub(super) fn voice_key_up(
        &mut self,
        event: &gpui::KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = &self.voice else {
            return false;
        };
        let prefs = self.voice_settings.prefs.clone();
        if prefs.input_mode != "push_to_talk" {
            return false;
        }
        let key = event.keystroke.key.to_lowercase();
        let _ = window;
        let released = panel.update(cx, |panel, _| panel.release_push_to_talk_key(&key));
        if released {
            cx.notify();
        }
        released
    }

    /// A required modifier was released while the main key is still down.
    pub(super) fn voice_modifiers_changed(
        &mut self,
        modifiers: gpui::Modifiers,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(panel) = &self.voice else {
            return false;
        };
        let released = panel.update(cx, |panel, _| {
            panel.release_push_to_talk_modifiers(
                modifiers.control,
                modifiers.shift,
                modifiers.alt,
                modifiers.platform,
            )
        });
        if released {
            cx.notify();
        }
        released
    }

    /// Mouse forwarding for the player drag/resize. The player can leave its
    /// own bounds while the pointer is captured by the window. A move without
    /// the left button held means the release was lost outside the window, so
    /// the drag ends instead of sticking to the cursor.
    pub(super) fn voice_pointer_moved(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        pressed_left: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &self.voice else {
            return;
        };
        let (player_drag, audio_drag) = {
            let voice = panel.read(cx);
            (voice.player_dragging(), voice.stream_audio_dragging())
        };
        if !player_drag && !audio_drag {
            return;
        }
        if !pressed_left {
            panel.update(cx, |panel, cx| {
                if player_drag {
                    panel.player_pointer_up();
                }
                if audio_drag {
                    panel.stream_audio_pointer_up(cx);
                }
                cx.notify();
            });
            cx.notify();
            return;
        }
        let (x, y) = (position.x.into(), position.y.into());
        panel.update(cx, |panel, cx| {
            if player_drag {
                panel.player_pointer_moved(x, y, cx);
            }
            if audio_drag {
                panel.stream_audio_pointer_moved(x, true, cx);
            }
        });
        cx.notify();
    }

    pub(super) fn voice_pointer_released(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = &self.voice {
            let (player_drag, audio_drag) = {
                let voice = panel.read(cx);
                (voice.player_dragging(), voice.stream_audio_dragging())
            };
            if !player_drag && !audio_drag {
                return;
            }
            panel.update(cx, |panel, cx| {
                if player_drag {
                    panel.player_pointer_up();
                }
                if audio_drag {
                    panel.stream_audio_pointer_up(cx);
                }
            });
            cx.notify();
        }
    }
}
