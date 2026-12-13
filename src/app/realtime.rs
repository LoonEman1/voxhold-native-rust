use super::ui::notification_hwnd;
pub(super) use super::ui::reconnect_status_line;
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

impl Voxhold {
    pub(super) fn start_realtime(
        &mut self,
        client: Client,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (subscription, desired) = tokio::sync::watch::channel(None);
        self.event_subscription = Some(subscription);
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        let overflow = std::sync::Arc::new(AtomicBool::new(false));
        self.events_overflow = overflow.clone();
        self.events = Some(tx.clone());
        let link = std::sync::Arc::new(AtomicBool::new(false));
        self.realtime_link = Some(link.clone());
        let link_notify = std::sync::Arc::new(tokio::sync::Notify::new());
        self.realtime_link_notify = Some(link_notify.clone());
        let wake = std::sync::Arc::new(tokio::sync::Notify::new());
        self.realtime_wake = Some(wake.clone());
        let terminal_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        self.realtime_terminal = Some(terminal_slot.clone());
        self.realtime_reconnecting = false;
        let generation = self.realtime_generation;
        let seed = generation ^ super::power::process_random_seed();
        let socket_link_notify = link_notify.clone();
        self.event_task = Some(self.runtime.spawn(async move {
            let (mut connected, mut attempt) = (false, 0u32);
            let mut token_rx = client.subscribe_token_updates();
            let ready_reset = std::sync::Arc::new(AtomicBool::new(false));
            loop {
                let (sender, overflow, ready_flag, notify) = (
                    tx.clone(),
                    overflow.clone(),
                    ready_reset.clone(),
                    socket_link_notify.clone(),
                );
                let result = client
                    .subscribe_channels(desired.clone(), |mut event| {
                        if event.kind == "ready" {
                            link.store(false, Ordering::Relaxed);
                            ready_flag.store(true, Ordering::Relaxed);
                            if std::mem::replace(&mut connected, true) {
                                event.kind = "native.reconnected".into();
                            }
                        }
                        if sender.try_send(event).is_err() {
                            overflow.store(true, Ordering::Relaxed);
                            notify.notify_one();
                        }
                    })
                    .await;
                if ready_reset.swap(false, Ordering::Relaxed) {
                    attempt = 0;
                }
                match result {
                    Ok(()) => break,
                    Err(voxhold_api::Error::WebSocketTerminal {
                        reason,
                        user_message,
                    }) => {
                        if client
                            .wait_for_rotation_if_in_flight(&mut token_rx, &reason)
                            .await
                        {
                            attempt = 0;
                            continue;
                        }
                        let token_version = client.token_version();
                        if let Ok(mut guard) = terminal_slot.lock() {
                            *guard = Some((user_message.to_owned(), token_version));
                        }
                        tx.try_send(voxhold_api::RealtimeEvent {
                            kind: "native.ws_terminal".into(),
                            data: serde_json::json!({
                                "reason": reason,
                                "user_message": user_message,
                                "token_version": token_version,
                            }),
                            request_id: String::new(),
                        })
                        .ok();
                        socket_link_notify.notify_one();
                        break;
                    }
                    Err(_) => {
                        link.store(true, Ordering::Relaxed);
                        socket_link_notify.notify_one();
                        let delay = voxhold_api::ws_reconnect_delay(attempt, seed);
                        attempt = attempt.saturating_add(1);
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = wake.notified() => { attempt = 0; }
                            changed = token_rx.changed() => if changed.is_ok() { attempt = 0; },
                        }
                    }
                }
            }
        }));
        self.event_consumer = Some(Self::spawn_event_consumer(
            generation,
            rx,
            link_notify,
            window,
            cx,
        ));
    }

    fn spawn_event_consumer(
        generation: u64,
        mut rx: tokio::sync::mpsc::Receiver<voxhold_api::RealtimeEvent>,
        link_notify: std::sync::Arc<tokio::sync::Notify>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Task<()> {
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| loop {
            let Some(first) = race_event_or_link(&mut rx, &link_notify).await else {
                let _ = this.update_in(cx, |s, window, cx| {
                    if s.realtime_generation == generation && s.events.is_some() {
                        s.apply_realtime_events(Vec::new(), window, cx);
                    }
                });
                break;
            };
            let mut batch = Vec::new();
            if let Some(event) = first {
                batch.push(event);
                // Short ~16 ms coalescing window so bursts merge into one UI
                // batch while idle/tray periods remain at 0 Hz wakeups.
                executor.timer(std::time::Duration::from_millis(16)).await;
                while let Ok(ev) = rx.try_recv() {
                    batch.push(ev);
                }
            } else {
                while let Ok(ev) = rx.try_recv() {
                    batch.push(ev);
                }
            }
            let keep = this
                .update_in(cx, |s, window, cx| {
                    if s.realtime_generation != generation || s.events.is_none() {
                        return false;
                    }
                    s.apply_realtime_events(batch, window, cx);
                    s.realtime_generation == generation && s.events.is_some()
                })
                .unwrap_or(false);
            if !keep {
                break;
            }
        })
    }

    #[cfg(test)]
    pub(super) fn deliver_test_events(
        &mut self,
        events: Vec<voxhold_api::RealtimeEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_realtime_events(events, window, cx);
    }

    /// Apply one batch of realtime events. The overflow flag is folded into
    /// the batch so a dropped `channels.changed` or credential event still
    /// unconfirms the recordings snapshot even when no event remains.
    pub(super) fn apply_realtime_events(
        &mut self,
        events: Vec<voxhold_api::RealtimeEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The connection state is a shared flag, not an event: queue pressure
        // cannot lose it. The wakeup that notices a change repaints the banner.
        let link_reconnecting = self
            .realtime_link
            .as_ref()
            .is_some_and(|link| link.load(std::sync::atomic::Ordering::Relaxed));
        let status_changed = self.realtime_reconnecting != link_reconnecting;
        self.realtime_reconnecting = link_reconnecting;
        if let Some((msg, version)) = self
            .realtime_terminal
            .as_ref()
            .and_then(|slot| slot.lock().ok().and_then(|mut g| g.take()))
        {
            let stale = self
                .client
                .as_ref()
                .is_some_and(|c| c.token_version() != version);
            if !stale {
                self.expire_session_with_reason(msg, window, cx);
                return;
            }
        }
        if let Some(term) = events.iter().find(|e| e.kind == "native.ws_terminal") {
            let stale = self.client.as_ref().is_some_and(|c| {
                term.data["token_version"]
                    .as_u64()
                    .is_some_and(|v| c.token_version() != v)
            });
            if !stale {
                let msg = term.data["user_message"]
                    .as_str()
                    .unwrap_or("Сессия истекла. Войдите снова.");
                self.expire_session_with_reason(msg.to_owned(), window, cx);
                return;
            }
        }
        let changed = !events.is_empty();
        // A full queue may have dropped `channels.changed` or a credential
        // revocation, so the overflow itself must unconfirm the recordings
        // snapshot even when the batch is empty or the open chat is a personal
        // conversation.
        let reconnected = events
            .iter()
            .any(|event| event.kind == "native.reconnected");
        let overflow = self
            .events_overflow
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let mut resync = overflow;
        // A real dropped event still needs the ACL recheck, but during a retry
        // the loaded history must stay visible: the fresh connection performs
        // its own access/resync once `ready` and `native.reconnected` arrive.
        let mut access = overflow && self.channel != 0 && !link_reconnecting;
        let mut server_removed = false;
        let mut removed_attachments = Vec::new();
        let mut restart_history = false;
        let mut recents = false;
        let mut servers = false;
        let mut personal_channels = false;
        let mut pins = false;
        let mut conversation_reactions = Vec::new();
        let mut recording_access = overflow;
        let mut recording_event = false;
        #[cfg(feature = "voxhold-media")]
        let mut voice_rooms = false;
        for event in &events {
            self.forward_thread_event(event, window, cx);
            self.deliver_notification(event, window);
            // An own echo is also a confirmation of the in-flight send; the
            // event then continues through the normal history/recents path.
            self.confirm_send_from_event(event, window, cx);
            let effect = self.apply_realtime_event(&event.kind, &event.data);
            resync |= effect.resync;
            access |= effect.access;
            personal_channels |= effect.personal_channels;
            servers |= effect.servers;
            server_removed |= effect.server_removed;
            restart_history |= effect.restart_history;
            recents |= effect.recents;
            pins |= effect.pins;
            recording_access |= effect.recording_access;
            recording_event |= effect.recording_event;
            #[cfg(feature = "voxhold-media")]
            {
                voice_rooms |= effect.voice_rooms;
            }
            conversation_reactions.extend(effect.conversation_reactions);
            removed_attachments.extend(effect.attachments);
        }
        #[cfg(feature = "voxhold-media")]
        if voice_rooms {
            self.sync_voice_panel(cx);
        }
        if recording_access && !server_removed {
            self.invalidate_recordings(window, cx);
        }
        if reconnected {
            self.notify_network_online(cx);
        }
        if recents {
            self.refresh_recents(cx);
        }
        if servers && !server_removed {
            self.refresh_servers(window, cx);
        }
        if pins {
            self.refresh_pins(cx);
        }
        for (conversation, message) in conversation_reactions {
            self.refresh_conversation_reaction(conversation, message, cx);
        }
        if !removed_attachments.is_empty() {
            restart_history |= self.purge_attachments(&removed_attachments, window, cx);
        }
        if server_removed {
            self.remove_current_server(window, cx);
        } else {
            if personal_channels && !access && self.server != 0 {
                if self.access_reload_in_flight {
                    self.access_refresh_again = true;
                } else {
                    self.reload_channels(window, cx);
                }
            }
            if access {
                // A personal conversation keeps its history, composer
                // and selection, but the server channel ACL may still
                // have changed. Drop the confirmed search snapshot and
                // every answer started under it before asking again.
                if self.in_conversation() {
                    // The `403` recheck owns a separate slot and can
                    // still return the old channel list. Release it
                    // together with the search snapshot so its late
                    // callback fails the owner check.
                    self.channel_snapshot_request = None;
                    self.search_permissions_request = None;
                    self.search_permissions_ready = false;
                    self.sync_search_permissions(cx);
                    if self.show_search {
                        self.refresh_search_permissions(window, cx);
                    }
                    // The open dialogue keeps its history and composer, but
                    // the server ACL still has to be refreshed: leaving
                    // `voice_unconfirmed` set would hide every room until an
                    // unrelated forced reload.
                    // The in-flight answer predates this event, so it cannot
                    // confirm the new ACL. Replace it once it returns; in a
                    // personal chat `invalidate_access` is a no-op, so the
                    // replacement must be started by the callback itself.
                    if self.access_reload_in_flight {
                        self.access_refresh_again = true;
                    } else {
                        #[cfg(feature = "voxhold-media")]
                        if self.voice_unconfirmed.contains(&self.server) {
                            self.reload_channels(window, cx);
                        }
                    }
                } else if self.access_reload_in_flight {
                    // Access changed: hide confirmed data first, then
                    // take a new authoritative channel snapshot and
                    // history.
                    self.access_refresh_again = true;
                } else {
                    self.invalidate_access(window, cx);
                }
            }
            // A reconnect or resync of an open personal conversation
            // must not be swallowed by a server-channel access event.
            if (resync || restart_history)
                && (self.in_conversation()
                    || (!self.access_pending && !self.access_reload_in_flight))
            {
                // A cancelled initial load would leave the chat empty,
                // so restart exactly one refresh after the batch.
                self.refresh_history(window, cx);
            }
        }
        if changed {
            self.sync_open_views(cx);
            // Deleting (or dropping from the window) the viewed message
            // closes the viewer before a late content answer arrives.
            let stale_viewer = self.media.viewer.as_ref().is_some_and(|viewer| {
                self.deleted_ids.contains(&viewer.key.message_id)
                    || !self
                        .messages
                        .iter()
                        .any(|row| row.id == viewer.key.message_id)
            });
            if stale_viewer {
                self.close_viewer(window);
            }
        }
        if changed || resync || access || recording_event || status_changed {
            cx.notify();
        }
    }
    /// A native notification is offered only while the setting is enabled and
    /// the window is not active. `window_active` is the single source of truth:
    /// `Window::is_window_active` caches the last `WM_ACTIVATE`, and `SW_HIDE`
    /// does not reset it. A failed tray call does not remember the key, so the
    /// next identical event can retry.
    pub(super) fn deliver_notification(
        &mut self,
        event: &voxhold_api::RealtimeEvent,
        window: &Window,
    ) {
        // A quit is already removing the icon; a queued balloon must not
        // register it again after `NIM_DELETE`.
        if self.quitting {
            return;
        }
        let Some((key, title, body)) = self.notifications.offer(
            &event.kind,
            &event.data,
            &self.auth.username,
            self.window_active,
        ) else {
            return;
        };
        let hwnd = notification_hwnd(window);
        match self.notification_tray.notification(hwnd, &title, &body) {
            Ok(()) => {
                self.notifications.shown(&key);
                // A balloon may be the call that finally registers the icon;
                // a stale close block would then keep the redundant exit
                // banner even though the tray works again.
                if self.notification_tray.is_available_for(hwnd) {
                    self.clear_tray_error();
                }
            }
            Err(error) => self.notifications.failed(error),
        }
    }
}

async fn race_event_or_link(
    rx: &mut tokio::sync::mpsc::Receiver<voxhold_api::RealtimeEvent>,
    link_notify: &tokio::sync::Notify,
) -> Option<Option<voxhold_api::RealtimeEvent>> {
    use std::future::Future;
    let mut recv_fut = std::pin::pin!(rx.recv());
    let mut link_fut = std::pin::pin!(link_notify.notified());
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(maybe_event) = recv_fut.as_mut().poll(cx) {
            return std::task::Poll::Ready(maybe_event.map(Some));
        }
        if let std::task::Poll::Ready(()) = link_fut.as_mut().poll(cx) {
            return std::task::Poll::Ready(Some(None));
        }
        std::task::Poll::Pending
    })
    .await
}
