use super::ui::RealtimeEffect;
use super::*;
use crate::history::{apply_reactions, merge_revision};

impl Voxhold {
    pub(super) fn message_in_scope(&self, message: &Message) -> bool {
        if self.in_conversation() {
            message.conversation_id == self.channel && message.thread_root_id.is_none()
        } else {
            message.channel_id == self.channel && message.thread_root_id.is_none()
        }
    }

    /// Thread rows live in their own timeline; only the root and its comments
    /// are forwarded there.
    pub(super) fn forward_thread_event(
        &mut self,
        event: &voxhold_api::RealtimeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = &self.thread else {
            return;
        };
        // A root deletion is a workspace operation: it must close the panel
        // and save the draft before the panel callback could re-enter the
        // workspace. Handling it inside `thread.update` would panic.
        if event.kind == "message.deleted"
            && event.data["channel_id"].as_i64() == Some(self.channel)
        {
            if let Some(id) = event.data["message_id"].as_i64() {
                if thread.read(cx).root_id() == id {
                    self.note_message_deleted(id, window, cx);
                    return;
                }
            }
        }
        thread.update(cx, |thread, cx| {
            thread.handle_event(&event.kind, &event.data, self.access_generation, cx)
        });
    }

    /// Merge one message while keeping the body revision and the separate
    /// reaction revision apart. Backend `message.updated` omits `reactions`, so
    /// replacing the object wholesale would reset them to version 0.
    pub(super) fn merge_message(&mut self, created: bool, message: Message) {
        if message.id <= 0
            || !self.message_in_scope(&message)
            || self.deleted_ids.contains(&message.id)
        {
            return;
        }
        let id = message.id;
        let position = self.messages.binary_search_by_key(&id, |row| row.id);
        match position {
            Ok(index) => merge_revision(&mut self.messages[index], message),
            Err(index) if created => {
                // A window that ends before the live tail is separated from it
                // by an unloaded range. Message ids are not contiguous, so a
                // higher id alone cannot prove that this row is adjacent: keep
                // it out of the visible window and, while "К последним" owns a
                // reset request, hold it for that request's confirmed page.
                if self.history_has_newer && self.messages.last().is_some_and(|row| row.id < id) {
                    self.buffer_behind_gap(message);
                    return;
                }
                if self.refresh_request.is_some() {
                    self.refresh_new_ids.insert(id);
                }
                let mut message = message;
                if let Some(edit) = self.pending_edits.remove(&id) {
                    merge_revision(&mut message, edit);
                }
                if let Some(update) = self.pending_reactions.remove(&id) {
                    apply_reactions(&mut message, update);
                }
                self.messages.insert(index, message);
            }
            Err(_) => {
                if self.pending_edits.len() >= 128 && !self.pending_edits.contains_key(&id) {
                    self.pending_edits.clear();
                }
                self.pending_edits
                    .entry(id)
                    .and_modify(|row| merge_revision(row, message.clone()))
                    .or_insert(message);
            }
        }
        // An older page or a late event cannot resurrect a deleted attachment.
        let purged = &self.media.purged;
        if let Ok(index) = self.messages.binary_search_by_key(&id, |row| row.id) {
            let row = &mut self.messages[index];
            crate::history::apply_attachment_tombstones(row, purged);
            self.history_rows.note_message_merge(row);
        }
    }

    /// Apply one realtime event to the active scope.
    ///
    /// A stale body revision never overwrites a confirmed row, a tombstone wins
    /// over late `created`/`updated` events and access events invalidate the
    /// confirmed scope before any late HTTP answer can be applied.
    pub(super) fn apply_realtime_event(
        &mut self,
        kind: &str,
        data: &serde_json::Value,
    ) -> RealtimeEffect {
        let mut effect = RealtimeEffect::default();
        match kind {
            "channel.subscribed" | "channel.sync_required"
                if data["server_id"].as_i64() == Some(self.server)
                    && data["channel_id"].as_i64() == Some(self.channel)
                    && (kind == "channel.sync_required"
                        || data["generation"].as_u64() == Some(self.access_generation)) =>
            {
                effect.resync = true;
            }
            "ready" => {
                // A reconnect can miss a permission change; unconfirm the
                // recordings snapshot before the next list request. The
                // reconnect status itself is driven by `realtime_link`, not by
                // this event, so a dropped `ready` cannot leave it stuck.
                effect.recording_access = true;
            }
            "native.reconnected" => {
                effect.recording_access = true;
                effect.recents = true;
                effect.servers = true;
                if self.in_conversation() {
                    // An open direct chat missed whatever arrived while the
                    // socket was down; refresh its history even when no server
                    // is selected.
                    effect.resync = true;
                    if self.server != 0 {
                        effect.personal_channels = true;
                    }
                } else if self.personal_mode {
                    if self.server != 0 {
                        effect.personal_channels = true;
                    }
                } else {
                    effect.access = self.server != 0;
                }
            }
            "native.subscription_forbidden"
                if data["server_id"].as_i64() == Some(self.server)
                    && data["channel_id"].as_i64() == Some(self.channel)
                    && data["generation"].as_u64() == Some(self.access_generation) =>
            {
                effect.access = true;
            }
            "channels.changed" | "channel.created" | "channel.updated" | "channel.deleted"
                if data["server_id"].as_i64() == Some(self.server) =>
            {
                effect.access = true;
                effect.recording_access = true;
                // Snapshots precede this event. Hide them until the fresh
                // channel list confirms the rooms that are still readable.
                // Without any voice surface there is nothing to hide; a later
                // room open still uses the confirmed channel list.
                #[cfg(feature = "voxhold-media")]
                if self.voice.is_some() || self.voice_channel != 0 || self.voice_room != 0 {
                    self.voice_unconfirmed.insert(self.server);
                }
            }
            "server.member_joined" | "server.member_role_updated"
                if data["server_id"].as_i64() == Some(self.server) =>
            {
                effect.recording_access = true;
                if let Ok(member) = serde_json::from_value::<Member>(data["member"].clone()) {
                    if member.user_id == self.self_user_id {
                        if let Some(server) = self
                            .servers
                            .iter_mut()
                            .find(|server| server.id == self.server)
                        {
                            server.role = member.role.clone();
                        }
                    }
                    self.members
                        .retain(|current| current.user_id != member.user_id);
                    self.members.push(member);
                    crate::members::sort_members(&mut self.members);
                }
                effect.access = true;
            }
            "server.member_removed" | "server.deleted" if data["server_id"].as_i64().is_some() => {
                let user_id = data["user_id"].as_i64();
                let server = data["server_id"].as_i64().unwrap_or_default();
                let removed = kind == "server.deleted" || user_id == Some(self.self_user_id);
                if removed {
                    self.online_by_server.remove(&server);
                }
                if server == self.server {
                    effect.server_removed = removed;
                    effect.recording_access = true;
                    self.members
                        .retain(|member| Some(member.user_id) != user_id);
                    effect.access = true;
                } else if removed {
                    self.servers.retain(|item| item.id != server);
                    self.drafts.borrow_mut().clear_server(server);
                    self.forget_server_sends(server);
                }
            }
            "recording.updated" => {
                if let Ok(record) = serde_json::from_value::<voxhold_api::Recording>(data.clone()) {
                    if record.server_id == self.server
                        && self
                            .recordings
                            .apply_event(record, super::recordings_ops::now_secs())
                    {
                        effect.recording_event = true;
                    }
                }
            }
            #[cfg(feature = "voxhold-media")]
            "stream.snapshot" => {
                let mut rooms: std::collections::HashMap<
                    (i64, i64),
                    Vec<voxhold_media::controller::Publication>,
                > = std::collections::HashMap::new();
                if let Some(streams) = data["streams"].as_array() {
                    for value in streams {
                        let Ok(publication) = serde_json::from_value::<
                            voxhold_media::controller::Publication,
                        >(value.clone()) else {
                            continue;
                        };
                        if publication.server_id <= 0
                            || publication.channel_id <= 0
                            || publication.publisher_connection_id.is_empty()
                        {
                            continue;
                        }
                        rooms
                            .entry((publication.server_id, publication.channel_id))
                            .or_default()
                            .push(publication);
                    }
                }
                self.voice_streams = rooms;
                effect.voice_rooms = true;
            }
            #[cfg(feature = "voxhold-media")]
            "stream.started" | "stream.updated" => {
                let Ok(publication) =
                    serde_json::from_value::<voxhold_media::controller::Publication>(data.clone())
                else {
                    return effect;
                };
                if publication.server_id <= 0
                    || publication.channel_id <= 0
                    || publication.publisher_connection_id.is_empty()
                {
                    return effect;
                }
                let key = (publication.server_id, publication.channel_id);
                let list = self.voice_streams.entry(key).or_default();
                if let Some(existing) = list
                    .iter_mut()
                    .find(|old| old.publisher_connection_id == publication.publisher_connection_id)
                {
                    *existing = publication;
                } else {
                    list.push(publication);
                }
                effect.voice_rooms = true;
            }
            #[cfg(feature = "voxhold-media")]
            "stream.stopped" => {
                let server = data["server_id"].as_i64().unwrap_or_default();
                let channel = data["channel_id"].as_i64().unwrap_or_default();
                let publisher = data["publisher_connection_id"].as_str().unwrap_or_default();
                if server <= 0 || channel <= 0 {
                    return effect;
                }
                let key = (server, channel);
                if let Some(list) = self.voice_streams.get_mut(&key) {
                    if publisher.is_empty() {
                        list.clear();
                    } else {
                        list.retain(|old| old.publisher_connection_id != publisher);
                    }
                    if list.is_empty() {
                        self.voice_streams.remove(&key);
                    }
                }
                effect.voice_rooms = true;
            }
            #[cfg(feature = "voxhold-media")]
            "voice.snapshot" => {
                let mut rooms: std::collections::HashMap<
                    (i64, i64),
                    Vec<voxhold_media::controller::Participant>,
                > = std::collections::HashMap::new();
                if let Some(participants) = data["participants"].as_array() {
                    for value in participants {
                        let Ok(participant) = serde_json::from_value::<
                            voxhold_media::controller::Participant,
                        >(value.clone()) else {
                            continue;
                        };
                        if participant.server_id <= 0
                            || participant.channel_id <= 0
                            || participant.connection_id.is_empty()
                        {
                            continue;
                        }
                        rooms
                            .entry((participant.server_id, participant.channel_id))
                            .or_default()
                            .push(participant);
                    }
                }
                self.voice_rooms = rooms;
                effect.voice_rooms = true;
            }
            #[cfg(feature = "voxhold-media")]
            "voice.participant_joined" | "voice.state_updated" | "voice.participant_left" => {
                let Ok(participant) =
                    serde_json::from_value::<voxhold_media::controller::Participant>(data.clone())
                else {
                    return effect;
                };
                if participant.connection_id.is_empty()
                    || participant.server_id <= 0
                    || participant.channel_id <= 0
                {
                    return effect;
                }
                for roster in self.voice_rooms.values_mut() {
                    roster.retain(|old| old.connection_id != participant.connection_id);
                }
                self.voice_rooms.retain(|_, roster| !roster.is_empty());
                if kind != "voice.participant_left" {
                    self.voice_rooms
                        .entry((participant.server_id, participant.channel_id))
                        .or_default()
                        .push(participant);
                }
                effect.voice_rooms = true;
            }
            "presence.snapshot" => {
                let mut next = std::collections::HashMap::new();
                if let Some(servers) = data["servers"].as_array() {
                    for server in servers {
                        if let (Some(id), Some(ids)) = (
                            server["server_id"].as_i64(),
                            server["online_user_ids"].as_array(),
                        ) {
                            next.insert(
                                id,
                                ids.iter().filter_map(serde_json::Value::as_i64).collect(),
                            );
                        }
                    }
                }
                self.online_by_server = next;
            }
            "presence.updated" => {
                if let (Some(server), Some(id)) =
                    (data["server_id"].as_i64(), data["user_id"].as_i64())
                {
                    let online = self.online_by_server.entry(server).or_default();
                    match data["status"].as_str() {
                        Some("online") => {
                            online.insert(id);
                        }
                        Some("offline") => {
                            online.remove(&id);
                        }
                        _ => {}
                    }
                    if let Some(at) = data["last_seen_at"].as_i64() {
                        let seen = self.roster.last_seen.entry(id).or_default();
                        *seen = (*seen).max(at);
                    }
                }
            }
            "channel.read_snapshot" if !self.access_pending => {
                if data["server_id"].as_i64() == Some(self.server)
                    && data["channel_id"].as_i64() == Some(self.channel)
                {
                    let mut mine = 0;
                    if let Some(reads) = data["reads"].as_array() {
                        for value in reads {
                            if let Ok(read) =
                                serde_json::from_value::<voxhold_api::ChannelRead>(value.clone())
                            {
                                let slot = self.reads.entry(read.user_id).or_default();
                                *slot = (*slot).max(read.last_read_message_id);
                                if read.user_id == self.self_user_id {
                                    mine = mine.max(read.last_read_message_id);
                                }
                            }
                        }
                    }
                    if mine > 0 {
                        let key = (self.server, self.channel);
                        let slot = self.channel_reads.entry(key).or_default();
                        let known_before = *slot;
                        *slot = (*slot).max(mine);
                        if self.unread_after == 0 && self.read_sent == 0 && known_before == 0 {
                            self.unread_after = *slot;
                        }
                    }
                }
            }
            "channel.read" if !self.access_pending => {
                if let Ok(read) = serde_json::from_value::<voxhold_api::ChannelRead>(data.clone()) {
                    if read.server_id == self.server && read.channel_id == self.channel {
                        let slot = self.reads.entry(read.user_id).or_default();
                        *slot = (*slot).max(read.last_read_message_id);
                        if read.user_id == self.self_user_id {
                            let known = self
                                .channel_reads
                                .entry((self.server, self.channel))
                                .or_default();
                            *known = (*known).max(read.last_read_message_id);
                        }
                    }
                }
            }
            "message.created" | "message.updated" if !self.access_pending => {
                if let Ok(message) = serde_json::from_value::<Message>(data.clone()) {
                    if message.channel_id == self.channel {
                        self.merge_message(kind == "message.created", message);
                        self.trim_history(false);
                    }
                }
            }
            "message.deleted" if !self.access_pending && !self.in_conversation() => {
                if data["channel_id"].as_i64() == Some(self.channel) {
                    if let Some(id) = data["message_id"].as_i64() {
                        self.deleted_ids.insert(id);
                        self.messages.retain(|m| m.id != id);
                        self.pending_edits.remove(&id);
                        self.pending_reactions.remove(&id);
                    }
                }
            }
            "conversation.message" => {
                if let Ok(message) = serde_json::from_value::<Message>(data.clone()) {
                    if self.in_conversation() && message.conversation_id == self.channel {
                        self.merge_message(true, message.clone());
                        self.trim_history(false);
                    }
                    self.note_conversation_message(&message);
                }
                effect.recents = true;
            }
            "conversation.deleted" => {
                let matches = self.in_conversation()
                    && data["conversation_id"].as_i64() == Some(self.channel);
                if matches {
                    if let Some(id) = data["message_id"].as_i64() {
                        self.deleted_ids.insert(id);
                        self.messages.retain(|row| row.id != id);
                        self.pending_edits.remove(&id);
                        self.pending_reactions.remove(&id);
                        self.selected_messages.retain(|row| *row != id);
                    }
                }
                effect.recents = true;
            }
            "conversation.changed" => {
                let matches = self.in_conversation()
                    && data["conversation_id"].as_i64() == Some(self.channel);
                if matches {
                    effect.resync = true;
                    self.conversations_reconcile = Some(messages::ConversationReconcile {
                        conversation: self.channel,
                        select_seq: self.conversation_select_seq,
                        epoch: self.messaging.epoch,
                        session: self.session_generation,
                    });
                }
                effect.recents = true;
            }
            "conversation.reactions" => {
                if self.in_conversation() && data["conversation_id"].as_i64() == Some(self.channel)
                {
                    if let Some(message_id) = data["message_id"].as_i64().filter(|id| *id > 0) {
                        effect
                            .conversation_reactions
                            .push((self.channel, message_id));
                    }
                }
            }
            "conversation.notification" => {
                effect.recents = true;
            }
            "conversation.read" => {
                if let Some(id) = data["conversation_id"].as_i64() {
                    self.note_conversation_read(id);
                }
                effect.recents = true;
            }
            "conversation.settings" => {
                if let (Some(id), Some(muted)) =
                    (data["conversation_id"].as_i64(), data["muted"].as_bool())
                {
                    self.apply_conversation_settings(id, muted);
                }
            }
            "attachments.changed" if !self.access_pending => {
                if data["channel_id"].as_i64() == Some(self.channel) {
                    let ids: Vec<String> = data["attachment_ids"]
                        .as_array()
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(serde_json::Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    if ids.is_empty() {
                        effect.resync = true;
                    } else {
                        let mut history_stale = false;
                        for id in &ids {
                            for message in &mut self.messages {
                                message
                                    .attachments
                                    .iter_mut()
                                    .filter(|f| f.id == *id)
                                    .for_each(|f| f.deleted = true);
                            }
                            history_stale |= self.media.mark_purged(id);
                        }
                        if history_stale {
                            effect.restart_history = self.invalidate_history_requests();
                        }
                        self.attachment_epoch = self.attachment_epoch.wrapping_add(1);
                        effect.attachments = ids;
                    }
                }
            }
            "message.pinned" | "message.unpinned" if !self.access_pending => {
                let channel = data["channel_id"]
                    .as_i64()
                    .or_else(|| data["message"]["channel_id"].as_i64());
                if channel == Some(self.channel) && !self.in_conversation() {
                    effect.pins = true;
                }
            }
            "message.reactions_changed" if !self.access_pending && !self.in_conversation() => {
                if let Ok(update) =
                    serde_json::from_value::<voxhold_api::ReactionsUpdate>(data.clone())
                {
                    if update.channel_id == self.channel
                        && !self.deleted_ids.contains(&update.message_id)
                    {
                        if let Some(message) =
                            self.messages.iter_mut().find(|m| m.id == update.message_id)
                        {
                            apply_reactions(message, update);
                        } else {
                            if self.pending_reactions.len() >= 128
                                && !self.pending_reactions.contains_key(&update.message_id)
                            {
                                self.pending_reactions.clear();
                            }
                            let entry = self
                                .pending_reactions
                                .entry(update.message_id)
                                .or_insert_with(|| update.clone());
                            if update.revision > entry.revision {
                                *entry = update;
                            }
                        }
                    }
                }
            }
            "notification.settings_updated" => {
                let server = data["server_id"].as_i64();
                let channel = data["channel_id"].as_i64();
                let mode = data["mode"].as_str().unwrap_or_default();
                if let Some(panel) = &mut self.channel_notifications {
                    if panel.server == server.unwrap_or_default()
                        && panel.channel == channel.unwrap_or_default()
                        && !mode.is_empty()
                    {
                        let edited = panel.mode != panel.saved;
                        panel.saved = mode.to_owned();
                        if !edited {
                            panel.mode = mode.to_owned();
                        }
                        panel.loaded = true;
                        panel.error.clear();
                        panel.epoch = panel.epoch.wrapping_add(1);
                    }
                }
            }
            "avatar.updated" => {
                if let Some(user) = data["user_id"].as_i64() {
                    let version = data["version"]
                        .as_str()
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned);
                    if let Some(member) = self.members.iter_mut().find(|m| m.user_id == user) {
                        member.avatar_version = version;
                    }
                    self.roster.failures.remove(&user);
                    self.roster.loading.remove(&user);
                }
            }
            _ => {}
        }
        effect
    }
}
