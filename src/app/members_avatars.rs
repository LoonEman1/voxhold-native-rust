use super::*;
use crate::members::{avatar_frame, Roster, AVATAR_CONCURRENCY};
use std::time::{Duration, Instant};

impl Voxhold {
    pub(super) fn reset_roster(&mut self, window: &mut Window) {
        for (_, (image, _)) in self.roster.avatars.drain() {
            let _ = window.drop_image(image);
        }
        self.roster = Roster::default();
    }

    pub(super) fn load_channel_members(&mut self, cx: &mut Context<Self>) {
        if !self.show_members
            || !self.roster.channel_tab
            || self.roster.channel_pending
            || self.roster.channel_ids.is_some()
            || self.access_pending
            || !self
                .channels
                .iter()
                .any(|channel| channel.id == self.channel && channel.readable())
        {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let (server, channel, access) = (self.server, self.channel, self.access_generation);
        self.roster.channel_request = self.roster.channel_request.wrapping_add(1);
        let request = self.roster.channel_request;
        self.roster.channel_pending = true;
        self.roster.channel_error = None;
        let runtime = self.runtime.clone();
        let task = cx.background_spawn(async move {
            runtime.block_on(client.channel_members(server, channel))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            if let Some(view) = this.upgrade() {
                let _ = view.update(cx, |s, cx| {
                    if (s.server, s.channel, s.access_generation) != (server, channel, access)
                        || s.roster.channel_request != request
                    {
                        return;
                    }
                    s.roster.channel_pending = false;
                    match result {
                        Ok(ids) => s.roster.channel_ids = Some(ids.into_iter().collect()),
                        Err(error) => s.roster.channel_error = Some(error.to_string()),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    pub(super) fn member_avatar(
        &mut self,
        user_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<std::sync::Arc<gpui::RenderImage>> {
        let version = self
            .members
            .iter()
            .find(|member| member.user_id == user_id)?
            .avatar_version
            .clone()
            .filter(|version| !version.is_empty())?;
        let key = (user_id, version.clone());
        if let Some((image, used)) = self.roster.avatars.get_mut(&key) {
            *used = Instant::now();
            return Some(image.clone());
        }
        self.request_avatar(user_id, version, window, cx);
        None
    }

    pub(super) fn request_avatar(
        &mut self,
        user_id: i64,
        version: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = (user_id, version);
        let now = Instant::now();
        if self.roster.avatars.contains_key(&key)
            || self.roster.loading.contains_key(&user_id)
            || self.roster.loading.len() >= AVATAR_CONCURRENCY
            || self
                .roster
                .failures
                .get(&user_id)
                .is_some_and(|(version, until)| *version == key.1 && *until > now)
        {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let access = self.access_generation;
        let runtime = self.runtime.clone();
        let version = key.1.clone();
        let task = cx.background_spawn(async move {
            runtime
                .block_on(client.avatar(user_id, &version))
                .map(avatar_frame)
        });
        let fetch = cx.spawn_in(window, async move |this, window| {
            let result = task.await;
            let _ = this.update_in(window, |s, window, cx| {
                if s.access_generation != access {
                    return;
                }
                // Keep the running task in a local until its update completes.
                let _finished = s.roster.loading.remove(&user_id);
                if !s.members.iter().any(|member| {
                    member.user_id == user_id && member.avatar_version.as_ref() == Some(&key.1)
                }) {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(frame) => {
                        s.roster.failures.remove(&user_id);
                        let render =
                            std::sync::Arc::new(gpui::RenderImage::new(smallvec::smallvec![frame]));
                        if let Some(evicted) = s.roster.cache_avatar(key, render) {
                            let _ = window.drop_image(evicted);
                        }
                    }
                    Err(_) => {
                        s.roster
                            .failures
                            .insert(user_id, (key.1, Instant::now() + Duration::from_secs(20)));
                        s.ensure_avatar_retry_timer(window, cx);
                    }
                }
                cx.notify();
            });
        });
        self.roster.loading.insert(user_id, fetch);
    }

    pub(super) fn ensure_avatar_retry_timer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = Instant::now();
        let Some(delay) = self.roster.failures.next_retry(now) else {
            return;
        };
        let at = now + delay;
        if self
            .roster
            .failure_wake_at
            .is_some_and(|scheduled| scheduled <= at)
        {
            return;
        }
        let access = self.access_generation;
        let timer = cx.background_executor().timer(delay);
        let handle = cx.spawn_in(window, async move |this, window| {
            timer.await;
            let _ = this.update_in(window, |s, window, cx| {
                if s.access_generation != access {
                    return;
                }
                s.roster.failure_wake_at = None;
                s.ensure_avatar_retry_timer(window, cx);
                cx.notify();
            });
        });
        self.roster.failure_wakeup = Some(handle);
        self.roster.failure_wake_at = Some(at);
    }
}
