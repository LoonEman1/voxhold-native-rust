use super::*;

impl Voxhold {
    pub(super) fn submit_instance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.instance.read(cx).value().to_string();
        let Some(origin) = self.auth.submit_instance(&raw) else {
            cx.notify();
            return;
        };
        // The address is confirmed: the canonical origin and the transition to
        // the login step stand even when the local preference cannot be
        // written. The checkbox state is persisted with the origin, so an
        // unchecked box also clears a previously remembered address.
        let prefs = crate::instance_prefs::InstancePrefs {
            remember: self.auth.remember_instance,
            instance: Some(origin.clone()),
        };
        let path = self.instance_path.clone().unwrap_or_default();
        let origin_check = origin.clone();
        let task = cx.background_spawn(async move { prefs.save(&path) });
        cx.spawn(async move |this, cx| {
            if task.await.is_err() {
                let _ = this.update(cx, |s, cx| {
                    if s.auth.origin == origin_check {
                        s.auth.status = crate::instance_prefs::SAVE_ERROR.to_string();
                        cx.notify();
                    }
                });
            }
        })
        .detach();
        // Show the canonical origin that the login step and the session
        // will use (no trailing slash, no default port).
        self.instance.update(cx, |input, cx| {
            input.set_value(origin, window, cx);
        });
        self.username
            .update(cx, |input, cx| input.focus(window, cx));
        // The startup check already ran exactly once. A manual address never
        // starts a hidden restoration of the previous account: the editable
        // login form is the only surface from here.
        self.startup_restoring = false;
        self.auto_attempt = self.auto_attempt.wrapping_add(1);
        self.auth.auto_login = false;
        self.auth.auto_retry = false;
        self.auth.remember_login = false;
        self.auto_record = None;
        self.migration_pending = false;
        cx.notify();
    }

    /// Back to the address step; keeps the confirmed origin. An automatic
    /// attempt belongs to the login step, so it is cancelled logically; its
    /// late answer is ignored by the attempt id.
    pub(super) fn back_to_instance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.auth.busy {
            return;
        }
        self.auto_attempt = self.auto_attempt.wrapping_add(1);
        self.auth.auto_login = false;
        self.auth.auto_retry = false;
        self.auth.remember_login = false;
        self.auto_record = None;
        self.migration_pending = false;
        self.startup_restoring = false;
        self.auth.screen = auth::AuthScreen::Instance;
        self.auth.status.clear();
        self.password
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.instance.update(cx, |input, cx| {
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn submit_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let user = self.username.read(cx).value().to_string();
        let pass = self.password.read(cx).value().to_string();
        // An empty form must not cancel a running automatic attempt; a filled
        // one supersedes it below.
        if self.auth.auto_login && (user.trim().chars().count() < 3 || pass.chars().count() < 8) {
            cx.notify();
            return;
        }
        let Some(request) = self.auth.submit_login(&user, &pass) else {
            cx.notify();
            return;
        };
        // A manual attempt owns the screen now. Any automatic answer that is
        // still in flight can no longer enter the workspace or touch the box.
        self.auto_attempt = self.auto_attempt.wrapping_add(1);
        self.auth.auto_login = false;
        self.auth.auto_retry = false;
        self.auto_record = None;
        self.migration_pending = false;
        self.startup_restoring = false;
        self.remember_error.clear();
        self.error.clear();
        cx.notify();
        let attempt = request.attempt;
        let origin = request.origin.clone();
        let rt = self.runtime.clone();
        let task = cx.background_spawn(async move {
            rt.block_on(async move {
                let mut c = Client::new(&origin).map_err(|e| e.to_string())?;
                let login = c
                    .login(&request.username, &request.password)
                    .await
                    .map_err(|e| auth::AuthState::describe_error(&e))?;
                // The login answer already carries the identity; a separate
                // profile request is no longer needed for `self_user_id`.
                let session = crate::auth_session::Session::new(
                    c.origin(),
                    login.user_id,
                    login.username.clone(),
                    login.token.clone(),
                    login.expires_at,
                )
                .ok_or_else(|| "Сервер не вернул сессию.".to_string())?;
                let servers = c
                    .servers()
                    .await
                    .map_err(|e| auth::AuthState::describe_error(&e))?;
                Ok::<_, String>((c, servers, session))
            })
        });
        cx.spawn_in(window, async move |this, window| {
            let result = task.await;
            let _ = this.update_in(window, |s, window, cx| {
                let outcome = result.as_ref().map(|_| ()).map_err(|e| e.clone());
                if !s.auth.finish_login(attempt, &outcome) {
                    cx.notify();
                    return;
                }
                let Ok((c, servers, login_session)) = result else {
                    return;
                };
                s.password
                    .update(cx, |input, cx| input.set_value("", window, cx));
                let origin = login_session.origin().to_owned();
                let account = login_session.username().to_owned();
                let user_id = login_session.user_id();
                let token = login_session.token().to_owned();
                let expires_at = login_session.expires_at();
                s.enter_workspace(c, servers, login_session, window, cx);
                // The box may have been toggled while the answer was in flight;
                // the state at completion decides, not the state at submit.
                let remember = s.auth.remember_login;
                s.remember_manual_login(
                    remember, origin, account, user_id, token, expires_at, window, cx,
                );
            });
        })
        .detach();
    }

    /// The single successful completion of a sign-in, used by the password
    /// form and by the remembered session. Everything that belongs to a new
    /// session is installed here, so both paths cannot drift apart.
    pub(super) fn enter_workspace(
        &mut self,
        c: Client,
        servers: Vec<Server>,
        login_session: crate::auth_session::Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The attachment panel captures the shared draft set when it is
        // created, so the kept set must be installed first. A different
        // account or origin gets a clean set.
        self.restore_drafts(&login_session);
        let runtime = self.runtime.clone();
        let attachment_client = c.clone();
        let drafts = self.drafts.clone();
        let attachments = cx.new(|cx| {
            let mut panel =
                attachments::Attachments::new(attachment_client, runtime, drafts, window, cx);
            panel.set_palette(self.palette);
            panel
        });
        // The composer's send button and file row depend on the draft owned by
        // this child entity; a notify keeps both in step.
        cx.observe_in(&attachments, window, |_s, _attachments, _window, cx| {
            cx.notify();
        })
        .detach();
        self.attachments = Some(attachments);
        self.personal = Some(personal_settings::PersonalSettings::new(window, cx));
        self.server_settings = Some(server_settings::ServerSettings::new(window, cx));
        self.channel_settings = Some(channel_settings::ChannelSettings::new(window, cx));
        self.channel_notifications = Some(channel_settings::ChannelNotifications::new());
        self.self_user_id = login_session.user_id();
        self.auth.username = login_session.username().to_owned();
        self.active_profile_save = None;
        self.notification_saves.clear();
        self.client = Some(c.clone());
        self.adopt_session(login_session, window, cx);
        self.start_realtime(c, window, cx);
        self.notify_network_online(cx);
        self.servers = servers;
        self.auth.status = "Choose a server".into();
        // Go selects the first server after login; an empty list leaves
        // the workspace on its empty state. This also gives narrow
        // layouts a working channel list even without the rail.
        self.shell_initialized = false;
        let first_server = self.servers.first().map(|server| server.id);
        if let Some(id) = first_server {
            self.select_server(id, window, cx);
        } else {
            // The web loads the personal index regardless of the selected
            // server. An account without servers still has conversations.
            self.refresh_recents(cx);
        }
        cx.notify();
    }

    /// A real logout: the local session and every job that belongs to it are
    /// stopped immediately, then one best-effort `POST /auth/logout` revokes the
    /// captured token. A network failure cannot keep the user signed in.
    ///
    /// The first interactive surface is the address form, not the login form:
    /// this profile's remembered logins and their target are removed in one
    /// local operation, which also works offline.
    pub(super) fn logout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Taking the revocation clears the credential, so a second logout (or a
        // late 401) cannot schedule a duplicate server request.
        let revocation = self
            .session
            .as_mut()
            .and_then(|session| session.take_revocation());
        let pooled_client = self.client.clone();
        self.end_session(window, cx, String::new());
        // An explicit logout never keeps drafts for a later sign-in.
        self.saved_drafts = None;
        self.remember_error.clear();
        self.auth.screen = auth::AuthScreen::Instance;
        self.auth.status.clear();
        self.auth.remember_login = false;
        self.auth.auto_retry = false;
        self.auto_attempt = self.auto_attempt.wrapping_add(1);
        self.auto_record = None;
        self.last_stored_token = None;
        self.migration_pending = false;
        // The address form takes focus on the next frame.
        self.initial_focus_done = false;
        self.clear_saved_logins(window, cx);
        if let Some(revocation) = revocation {
            let runtime = self.runtime.clone();
            runtime.spawn(async move {
                let client = pooled_client
                    .filter(|c| c.origin() == revocation.origin)
                    .or_else(|| Client::new(&revocation.origin).ok());
                if let Some(client) = client {
                    // Best effort: no token, response or error goes to a log.
                    let _ = client.logout_token(&revocation.token).await;
                }
            });
        }
        cx.notify();
    }

    /// A confirmed loss of the session (expired token, `401` on refresh, or
    /// terminal WebSocket `1008` close). The token is invalid, so only local
    /// state is cleared. The remembered record cannot be used any more and is
    /// deleted even when offline.
    fn expire_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.expire_session_with_reason("Сессия истекла. Войдите снова.".into(), window, cx);
    }

    pub(super) fn expire_session_with_reason(
        &mut self,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(client) = self.client.as_ref() {
            client.set_refresh_in_flight(false);
        }
        let stored = self.session.as_ref().map(|session| {
            (
                session.origin().to_owned(),
                session.username().to_owned(),
                session.token().to_owned(),
            )
        });
        // Keep the drafts of this account in memory. This runs before
        // `end_session`, whose normal clear empties the live (now new) set.
        self.preserve_drafts(window, cx);
        if let Some(session) = self.session.as_mut() {
            session.invalidate();
        }
        self.end_session(window, cx, reason);
        self.forget_stored(stored, window, cx);
    }

    /// Move the current drafts out of the live slot before the session is
    /// cleared. The composer of the open chat and an open thread save through
    /// their normal paths first; the old attachment scope is invalidated so a
    /// late file-dialog or paste answer cannot append to the kept set.
    fn preserve_drafts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((origin, user_id)) = self
            .session
            .as_ref()
            .map(|session| (session.origin().to_owned(), session.user_id()))
        else {
            return;
        };
        self.save_composer_draft(cx);
        self.close_thread(window, cx);
        if let Some(panel) = self.attachments.as_ref() {
            panel.update(cx, |panel, cx| panel.set_scope(None, false, cx));
        }
        let drafts = std::mem::replace(&mut self.drafts, draft::Drafts::shared());
        // Defensive, unreachable in the current flow: `saved_drafts` is filled
        // only here and taken by the next `enter_workspace`, so a live session
        // never coexists with a kept set. If a future path does, assigning over
        // the stale set drops it and releases its temporary clipboard files.
        self.saved_drafts = Some(SavedDrafts {
            origin,
            user_id,
            drafts,
        });
    }

    /// Install the kept drafts only for the account that owned them. Any other
    /// identity or origin clears the set through the normal path, which also
    /// removes temporary clipboard files.
    fn restore_drafts(&mut self, session: &crate::auth_session::Session) {
        let Some(saved) = self.saved_drafts.take() else {
            return;
        };
        if saved.origin == session.origin() && saved.user_id == session.user_id() {
            self.drafts = saved.drafts;
        } else {
            saved.drafts.borrow_mut().clear_all();
        }
    }

    /// Drop the whole signed-in state. `reason` is shown on the login screen;
    /// an empty reason is a normal logout.
    fn end_session(&mut self, window: &mut Window, cx: &mut Context<Self>, reason: String) {
        self.stop_session_clock();
        // Any write that captured the previous generation must not apply: a
        // save still queued from before the logout cannot revive the record,
        // and a delete from this session cannot remove a later login.
        self.session_store.bump_epoch();
        self.auto_attempt = self.auto_attempt.wrapping_add(1);
        self.last_stored_token = None;
        self.auto_record = None;
        self.remember_error.clear();
        let origin = self
            .session
            .as_ref()
            .map(|session| session.origin().to_owned())
            .unwrap_or_else(|| self.auth.origin.clone());
        let remember_instance = self.auth.remember_instance;
        self.session = None;
        self.session_epoch = self.session_epoch.wrapping_add(1);
        self.session_gate.reset();
        self.stop_voice_preview();
        self.stop_voice_meter();
        // A test tone or a preview error belongs to the signed-out session.
        self.voice_settings.tone_pending = false;
        self.voice_settings.tone_error.clear();
        self.voice_settings.preview_error.clear();
        self.voice_settings.device_notice.clear();
        self.stop_realtime();
        for (_, pending) in self.pending_sends.drain() {
            pending.abort.abort();
        }
        self.unconfirmed_sends.clear();
        // The pending voice save would be aborted by the generation bump; write
        // it before the session it belongs to goes away.
        self.voice_settings.flush();
        self.session_generation = self.session_generation.wrapping_add(1);
        self.end_update_session();
        self.active_profile_save = None;
        self.notification_saves.clear();
        #[cfg(feature = "voxhold-media")]
        {
            self.abandon_voice(window, cx);
            // Room snapshots belong to the signed-in session.
            self.voice_rooms.clear();
            self.voice_streams.clear();
            self.voice_unconfirmed.clear();
            self.voice_chat_rooms.clear();
        }
        self.close_recordings(false, window, cx);
        self.recording_access_epoch = self.recording_access_epoch.wrapping_add(1);
        self.recordings.reset();
        self.recordings
            .set_access_epoch(self.recording_access_epoch);
        self.client = None;
        self.update_power_poll(cx);
        self.servers.clear();
        self.channels.clear();
        self.members.clear();
        self.messages.clear();
        self.reset_history_cache();
        self.deleted_ids.clear();
        self.pending_anchor = None;
        self.history_list.reset(0);
        self.before = None;
        self.has_more = false;
        self.history_has_newer = false;
        self.self_user_id = 0;
        self.server = 0;
        self.channel = 0;
        self.reset_roster(window);
        self.error.clear();
        self.composer_error.clear();
        self.busy = false;
        self.clear_media(window);
        self.drafts.borrow_mut().clear_all();
        self.generation = self.generation.wrapping_add(1);
        self.access_generation = self.access_generation.wrapping_add(1);
        self.request_seq = self.request_seq.wrapping_add(1);
        self.access_pending = false;
        self.access_reload_in_flight = false;
        self.access_refresh_again = false;
        self.refresh_request = None;
        self.refresh_again = false;
        self.refresh_new_ids.clear();
        self.clear_latest_buffer();
        self.pending_edits.clear();
        self.pending_reactions.clear();
        self.older_request = 0;
        self.loading_older = false;
        self.older_error.clear();
        self.older_retry_at = None;
        self.older_scheduled = false;
        self.read_scheduled = false;
        self.read_pending = false;
        self.read_retry_at = None;
        self.read_sent = 0;
        self.reads.clear();
        self.channel_reads.clear();
        self.unread_after = 0;
        self.reaction_requests.clear();
        self.conversation_reaction_requests.clear();
        self.search_permissions_request = None;
        self.search_permissions_ready = false;
        self.recent_reactions.borrow_mut().clear();
        self.scrollbar_drag = None;
        self.context_request = None;
        self.pending_jump = None;
        self.history_reset_pending = false;
        self.hovered_message = 0;
        self.message_menu = None;
        self.member_menu = None;
        self.channel_menu = None;
        self.forward = None;
        self.close_edit();
        self.confirm_delete = None;
        self.action_requests.clear();
        self.action_error = None;
        self.action_notice.clear();
        self.selected_messages.clear();
        self.pinned_ids.clear();
        self.pinned_request = None;
        self.highlighted_message = None;
        self.thread = None;
        self.show_thread = false;
        self.conversation = None;
        self.conversations.clear();
        self.recents_request = None;
        self.recents_again = false;
        // The personal surface belongs to the signed-in account. Keep no
        // selection, filter, search, creator, notification or cursor state for
        // the next account; the new workspace always starts from a fresh index.
        self.personal_mode = false;
        self.personal_return = None;
        self.conversations_reconcile = None;
        self.conversation_select_seq = self.conversation_select_seq.wrapping_add(1);
        self.messaging.reset(window, cx);
        self._creator_subscriptions.clear();
        self.pending_personal_cleanup = false;
        self.channel_snapshot_request = None;
        self.attachments = None;
        self.personal = None;
        self.server_settings = None;
        self.channel_settings = None;
        self.channel_notifications = None;
        self.active_settings = None;
        self.settings_return_focus = None;
        self.settings_ring.clear();
        self.search = None;
        self.show_search = false;
        self.show_servers = false;
        self.pending_return_channel = None;
        self.personal_members = false;
        self.auth = auth::AuthState::with_prefill(&origin);
        self.auth.screen = auth::AuthScreen::Login;
        self.auth.status = reason;
        self.auth.remember_instance = remember_instance;
        self.username
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.composer
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.password
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.instance.update(cx, |input, cx| {
            input.set_value(self.auth.origin.clone(), window, cx);
        });
        self.shell_initialized = false;
        self.initial_focus_done = false;
        cx.notify();
    }

    /// Install the one session owner and start its expiry/refresh timer.
    fn adopt_session(
        &mut self,
        session: crate::auth_session::Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session = Some(session);
        self.session_epoch = self.session_epoch.wrapping_add(1);
        // A new login owns a fresh generation in memory immediately, so a
        // write or a delete that was queued by the previous session is stale
        // even if it runs later. Nothing is read or written here: the
        // generation is claimed on disk by the first write of this session
        // (`begin_login` inside the background save/cleanup task), so the UI
        // thread never waits for DPAPI or the named lock.
        self.session_store.bump_epoch();
        self.auto_epoch = self.session_store.epoch();
        self.session_gate.reset();
        self.start_session_clock(window, cx);
        self.update_power_poll(cx);
    }

    pub(super) fn stop_session_clock(&mut self) {
        self.session_wake.notify_one();
        self.session_clock = None;
    }

    /// Event-driven session clock: waits directly until the next refresh or
    /// expiry deadline, waking immediately on `401` (`AuthShared::note_unauthorized`),
    /// power resume, or refresh completion. Zero wakeups when idle.
    fn start_session_clock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_session_clock();
        let epoch = self.session_epoch;
        let wake = self.session_wake.clone();
        let unauth = self
            .client
            .as_ref()
            .map(Client::subscribe_unauthorized)
            .unwrap_or_else(|| std::sync::Arc::new(tokio::sync::Notify::new()));
        let executor = cx.background_executor().clone();
        self.session_clock = Some(cx.spawn_in(window, async move |this, cx| loop {
            let next_delay = this.update_in(cx, |s, window, cx| {
                if s.session_epoch != epoch || s.session.is_none() {
                    return None;
                }
                if !s.check_unauthorized(window, cx) || !s.session_tick(window, cx) {
                    return None;
                }
                let now = crate::auth_session::now_unix();
                s.session
                    .as_ref()
                    .and_then(|session| s.session_gate.next_wake_secs(session, now))
                    .map(|secs| std::time::Duration::from_secs(secs.max(1)))
            });
            let Ok(Some(delay)) = next_delay else {
                break;
            };
            race_session_wake(executor.timer(delay), unauth.notified(), wake.notified()).await;
        }));
    }

    /// The shared client records every `401` with the token that was actually
    /// sent. Only a refusal of the current token ends the session; a late one
    /// from a token that was already rotated away is ignored.
    ///
    /// A refusal of the current token while its own rotation is in flight is
    /// not applied yet: the server revokes the old token before it answers
    /// `/auth/refresh`, so the answer may still deliver the new pair. The event
    /// stays queued (peek, no take) until that flight settles, exactly like
    /// `expire(expectedToken)` in `AuthContext.tsx` waits for the flight and
    /// then re-reads the token. This also keeps the drain from spinning on the
    /// same event inside one tick.
    pub(super) fn check_unauthorized(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        loop {
            let Some(token) = self
                .client
                .as_ref()
                .and_then(|client| client.peek_unauthorized())
            else {
                return true;
            };
            let (current, generation) = match self.session.as_ref() {
                Some(session) => (token == session.token(), session.generation()),
                None => (false, 0),
            };
            if !current {
                // A late refusal of a token that was already rotated away, or
                // of a session that has ended. Drop it now; it can never end a
                // future login.
                self.take_unauthorized();
                continue;
            }
            if self.session_gate.in_flight_for(generation) {
                // Wait for the refresh answer. The next tick re-reads the token:
                // a successful rotation makes this 401 stale, a terminal
                // failure ends the session anyway.
                return true;
            }
            self.take_unauthorized();
            // The state machine compares the refused token with the current one
            // once more and clears the credential only on a match.
            let matched = self
                .session
                .as_mut()
                .is_some_and(|session| session.handle_unauthorized(&token));
            if matched {
                self.expire_session(window, cx);
                return false;
            }
        }
    }

    fn take_unauthorized(&mut self) {
        if let Some(client) = self.client.as_ref() {
            client.take_unauthorized();
        }
    }

    /// One clock tick. Returns whether the timer should keep running.
    pub(super) fn session_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let now = crate::auth_session::now_unix();
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        let plan = self.session_gate.plan(session, now);
        match plan {
            crate::auth_session::Plan::Idle => false,
            crate::auth_session::Plan::Expired => {
                self.expire_session(window, cx);
                false
            }
            crate::auth_session::Plan::Waiting => true,
            crate::auth_session::Plan::Refresh { generation, token } => {
                let Some(origin) = self
                    .session
                    .as_ref()
                    .map(|session| session.origin().to_owned())
                else {
                    return false;
                };
                self.start_refresh(generation, token, origin, window, cx);
                true
            }
        }
    }

    /// Start the one allowed rotation. The request uses its own client with the
    /// exact token from the plan, so an ordinary request cannot change the
    /// credential under it. No automatic retry of a mutating call is attempted:
    /// only this idempotent token rotation is repeated, and only within the
    /// bounded backoff of the gate. A mutate retry may be added later solely
    /// where the server contract proves idempotency (W09a).
    fn start_refresh(
        &mut self,
        generation: u64,
        token: String,
        origin: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(client) = self.client.as_ref() {
            client.set_refresh_in_flight(true);
        }
        // The backend revokes the old token and closes the voice socket while
        // the refresh is in flight. Tell the existing handle now, so its close
        // waits for the answer instead of re-authorizing with the old token.
        #[cfg(feature = "voxhold-media")]
        if let Some(panel) = self.voice.clone() {
            panel.update(cx, |panel, _| panel.begin_token_rotation());
        }
        let epoch = self.session_epoch;
        let runtime = self.runtime.clone();
        let pooled_client = self
            .client
            .clone()
            .filter(|client| client.origin() == origin);
        let task = cx.background_spawn(async move {
            runtime.block_on(async move {
                let client = match pooled_client {
                    Some(client) => client,
                    None => Client::new(&origin)?,
                };
                client.refresh_token(&token).await
            })
        });
        cx.spawn_in(window, async move |this, window| {
            let result = task.await;
            let _ = this.update_in(window, |s, window, cx| {
                s.finish_refresh(epoch, generation, result, window, cx)
            });
        })
        .detach();
    }

    pub(super) fn finish_refresh(
        &mut self,
        epoch: u64,
        generation: u64,
        result: voxhold_api::Result<voxhold_api::SessionUpdate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A logout or another login owns the state now; this answer is stale.
        if self.session_epoch != epoch || self.session.is_none() {
            return;
        }
        self.session_gate.finish(generation);
        if let Some(client) = self.client.as_ref() {
            client.set_refresh_in_flight(false);
        }
        enum Step {
            Rotated,
            /// The credential is gone for good: 401, a rejected request or a
            /// malformed answer. No retry can repair any of them.
            Terminal,
            Retry,
            Ignore,
        }
        let mut rotation: Option<(String, String, String, String, i64)> = None;
        let step = match result {
            Ok(update) => {
                let before = self.session.as_ref().map(|session| {
                    (
                        session.token().to_owned(),
                        session.origin().to_owned(),
                        session.username().to_owned(),
                    )
                });
                let rotated = self.session.as_mut().is_some_and(|session| {
                    session.apply_rotation(generation, update.token, update.expires_at)
                });
                if rotated {
                    if let (Some((old_token, origin, account)), Some(session)) =
                        (before, self.session.as_ref())
                    {
                        rotation = Some((
                            old_token,
                            origin,
                            account,
                            session.token().to_owned(),
                            session.expires_at(),
                        ));
                    }
                    Step::Rotated
                } else {
                    Step::Ignore
                }
            }
            Err(error) => match crate::auth_session::classify_refresh_error(&error) {
                // The web client expires immediately for everything except the
                // transient set; only a 401 also names the refused credential.
                crate::auth_session::RefreshFailure::Unauthorized
                | crate::auth_session::RefreshFailure::Invalid => {
                    let current = self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.generation() == generation);
                    if current {
                        Step::Terminal
                    } else {
                        Step::Ignore
                    }
                }
                crate::auth_session::RefreshFailure::Transient => Step::Retry,
            },
        };
        match step {
            Step::Rotated => {
                self.session_gate.succeeded(generation);
                self.apply_rotated_token(window, cx);
                if let Some((old_token, origin, account, new_token, expires_at)) = rotation {
                    self.persist_rotation(
                        epoch, origin, account, old_token, new_token, expires_at, window, cx,
                    );
                }
            }
            Step::Terminal => self.expire_session(window, cx),
            Step::Retry => {
                #[cfg(feature = "voxhold-media")]
                if let Some(panel) = self.voice.clone() {
                    panel.update(cx, |panel, _| panel.abort_token_rotation());
                }
                let now = crate::auth_session::now_unix();
                let expired = self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.is_expired(now));
                if expired {
                    self.expire_session(window, cx);
                } else {
                    self.session_gate.retry_later(generation, now);
                }
            }
            Step::Ignore =>
            {
                #[cfg(feature = "voxhold-media")]
                if let Some(panel) = self.voice.clone() {
                    panel.update(cx, |panel, _| panel.abort_token_rotation());
                }
            }
        }
        self.session_wake.notify_one();
        cx.notify();
    }

    /// The rotation was accepted: every clone of the main client already shares
    /// the new credential, and `set_token` notifies any active account socket
    /// to send `auth.refresh` in-place without tearing down a healthy link.
    pub(super) fn apply_rotated_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(token) = self
            .session
            .as_ref()
            .map(|session| session.token().to_owned())
        else {
            return;
        };
        if let Some(client) = self.client.as_mut() {
            client.set_token(token);
        }
        if self.event_task.is_none() {
            if let Some(client) = self.client.clone() {
                self.start_realtime(client, window, cx);
            }
        }
        self.refresh_chat_subscription();
        #[cfg(feature = "voxhold-media")]
        if let Some(panel) = self.voice.clone() {
            let client = self.client.clone();
            // Keep the one live `VoiceHandle`. Its worker shares this client,
            // so it reads the new token on its own next authorization and
            // recovers the call/publication without a second join from the UI.
            panel.update(cx, |panel, _| {
                if let Some(client) = client {
                    panel.set_client(client);
                }
                panel.token_rotated();
            });
            self.refresh_voice_call(window, cx);
        }
        cx.notify();
    }
}

async fn race_session_wake<A, B, C>(a: A, b: B, c: C)
where
    A: std::future::Future,
    B: std::future::Future,
    C: std::future::Future,
{
    let mut a = std::pin::pin!(a);
    let mut b = std::pin::pin!(b);
    let mut c = std::pin::pin!(c);
    std::future::poll_fn(|cx| {
        if a.as_mut().poll(cx).is_ready()
            || b.as_mut().poll(cx).is_ready()
            || c.as_mut().poll(cx).is_ready()
        {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}
