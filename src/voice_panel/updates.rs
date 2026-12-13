//! Update application for the voice panel. Kept apart from the panel struct
//! and its poll loop so the ownership rules stay reviewable.

use super::*;

impl VoicePanel {
    pub(crate) fn apply_update(
        &mut self,
        update: VoiceUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if matches!(
            update,
            VoiceUpdate::ScreenShare(_) | VoiceUpdate::ScreenSources { .. }
        ) {
            let sources = matches!(update, VoiceUpdate::ScreenSources { .. });
            let repaint = self.apply_screen_update(update, window);
            if self.screen.open {
                self.begin_encoder_probe(cx);
            } else {
                self.cancel_encoder_probe();
            }
            if sources {
                // A fresh answer can add, remove or rename rows; only the
                // visible category is queued, and cached/pending ids skip.
                self.request_screen_previews(window, cx);
            } else {
                self.save_confirmed_stream_preferences(cx);
            }
            return repaint;
        }
        let mut repaint = true;
        match update {
            VoiceUpdate::Connecting => {
                self.transition_phase(CallPhase::Connecting, cx);
                self.status = "Подключение…".into();
                self.applied_audio = None;
                self.applied_output = None;
                // The previous session's sink stopped; its report must not
                // keep the room on the software path if this attempt opens
                // without a mixer (ADM) or is still starting one.
                self.playout = None;
                self.controls.muted = true;
                self.sync_output_gain();
                self.release_push_to_talk();
                self.clear_speaking(cx);
            }
            VoiceUpdate::Connected => {
                if self.phase != CallPhase::Connected {
                    self.transition_phase(CallPhase::Connected, cx);
                    self.status = "Подключено".into();
                    self.refresh_capture();
                }
            }
            VoiceUpdate::Reconnecting => {
                self.transition_phase(CallPhase::Reconnecting, cx);
                self.status = "Восстанавливаем соединение…".into();
                self.applied_audio = None;
                self.applied_output = None;
                // A `Playout` report is session state: the old sink is gone,
                // and keeping its `running, Stable` snapshot would make the
                // next session look software even when its mixer never opened
                // and the ADM plays the room.
                self.playout = None;
                self.controls.muted = true;
                // The next session starts before its playback path is known:
                // hand it the stored percentage again.
                self.sync_output_gain();
                self.release_push_to_talk();
                // Go drops the confirmed roster until the fresh join; a
                // stale list must not look like a live call during a
                // reconnect.
                self.participants.clear();
                self.clear_speaking(cx);
                self.tracks.clear();
            }
            VoiceUpdate::Participants(participants) => {
                self.participants = participants;
                self.refresh_server_mute();
                self.local_mutes.retain(|connection| {
                    self.participants
                        .iter()
                        .any(|participant| &participant.connection_id == connection)
                });
            }
            VoiceUpdate::SelfConnection(connection) => {
                if self.self_connection != connection {
                    self.self_connection = connection;
                    self.refresh_server_mute();
                }
            }
            VoiceUpdate::Speaking(speaking) => {
                repaint = self.set_speaking(speaking, cx);
            }
            VoiceUpdate::LocalLevel { level, speaking } => {
                repaint = self.update_local_level(level, speaking, cx);
            }
            VoiceUpdate::Tracks(tracks) => self.tracks = tracks,
            VoiceUpdate::Streams(streams) => {
                self.streams = streams;
                // The slot count may have changed under an open picker or a
                // pending capture preparation.
                self.sync_screen_access();
            }
            VoiceUpdate::StreamStatus { selection, status } => {
                if self.watching_selection != Some(selection) {
                    return false;
                }
                if status.is_empty() {
                    self.close_player_in_window(window, cx);
                } else {
                    self.stream_status = status;
                    self.stream_error.clear();
                }
            }
            VoiceUpdate::StreamError { selection, error } => {
                if self.watching_selection != Some(selection) {
                    return false;
                }
                self.stream_error = error;
                self.stream_status.clear();
                self.stream_connected = false;
                self.clear_player_frame(window);
            }
            VoiceUpdate::StreamAudio { selection, error } => {
                if self.watching_selection != Some(selection) {
                    return false;
                }
                // Keep the frame and the peer: the previous output may still be
                // playing after a successful rollback.
                self.stream_audio_error = error.unwrap_or_default();
            }
            VoiceUpdate::StreamAudioMode {
                selection,
                attempt,
                revision,
                mode,
            } => {
                repaint = self.apply_stream_audio_mode(selection, attempt, revision, mode);
            }
            VoiceUpdate::StreamConnected {
                selection,
                connected,
            } => {
                if self.watching_selection != Some(selection) {
                    return false;
                }
                self.stream_connected = connected;
            }
            VoiceUpdate::DeviceError(error) => {
                // A notice is not proof that the saved choice is dead: the
                // typed `InputApplied` result below is the only thing allowed
                // to replace `controls.input`. Clearing it here let a late
                // notice undo a newer explicit selection.
                self.device_error = error;
            }
            VoiceUpdate::InputApplied {
                generation,
                input,
                error,
            } => {
                // A result for an older explicit request must not overwrite a
                // newer selection. Zero is an engine-initiated fallback and is
                // always the current applied device.
                if generation != 0 {
                    if generation < self.input_generation {
                        return false;
                    }
                    self.input_generation = generation;
                }
                self.controls.input = input;
                // A typed success means the saved (or fallback) input opened:
                // an earlier hot-unplug notice is stale now.
                self.device_error = error.unwrap_or_default();
            }
            VoiceUpdate::Output {
                applied,
                audible,
                working,
                error,
            } => {
                // The room path reports the endpoint it actually opened. Keep
                // the live controls on that value so the next PTT/mute State
                // does not send an obsolete `index:name` back. On a total
                // failure (`!audible && !working`), do not clobber the user's
                // persisted preference via `applied_output`.
                if audible || working {
                    self.controls.output = applied.clone();
                    self.applied_output = Some(applied);
                } else {
                    self.applied_output = None;
                }
                self.device_error = error.unwrap_or_default();
            }
            VoiceUpdate::AudioMode(applied) => {
                self.applied_audio = Some(applied);
                // ADM has no numeric room gain: clear it while that path plays
                // and put the stored percentage back when the software mixer
                // returns, without waiting for the settings tab.
                self.sync_output_gain();
            }
            VoiceUpdate::Playout(stats) => {
                let state_changed = self
                    .playout
                    .as_ref()
                    .is_none_or(|prev| prev.running != stats.running);
                let visible_changed = self
                    .playout
                    .as_ref()
                    .is_none_or(|prev| playout_display_changed(prev, &stats));
                self.playout = Some(stats);
                // A final `AdmFallback` report or a reopened mixer changes the
                // playback path: keep the sent numeric gain in step.
                self.sync_output_gain();
                repaint = state_changed
                    || (self.room_painted && !self.player_fullscreen && visible_changed);
            }
            VoiceUpdate::Ended(error) => {
                self.handle.take();
                self.last_video_paused = None;
                self.reset_screen(window);
                self.applied_audio = None;
                self.applied_output = None;
                self.restore_output_gain();
                self.server_muted = false;
                self.self_connection = None;
                self.playout = None;
                self.controls.muted = true;
                self.ptt_held = false;
                self.ptt_combo = None;
                self.close_player_in_window(window, cx);
                self.call_channel = 0;
                self.transition_phase(
                    if error.is_some() {
                        CallPhase::Failed
                    } else {
                        CallPhase::Idle
                    },
                    cx,
                );
                self.error = error.unwrap_or_default();
                self.status.clear();
                self.participants.clear();
                self.clear_speaking(cx);
                self.tracks.clear();
                self.streams.clear();
            }
            VoiceUpdate::ScreenShare(_) | VoiceUpdate::ScreenSources { .. } => {}
        }
        repaint
    }

    pub(super) fn notify_speaking_changed(&self, cx: &mut gpui::App) {
        if let Some(handler) = &self.speaking_handler {
            handler(cx);
        }
    }

    fn update_local_level(&mut self, level: f64, speaking: bool, cx: &mut Context<Self>) -> bool {
        let speaking = speaking && self.phase == CallPhase::Connected && !self.controls.muted;
        let changed = self.local_speaking != speaking;
        // While muted, suppress UI repaints on noisy pre-gate updates while still
        // recording `local_level` for tests/settings transitions before `refresh_capture`.
        let effective = if self.controls.muted { 0.0 } else { level };
        let prev_effective = if self.controls.muted {
            0.0
        } else {
            self.local_level
        };
        self.local_speaking = speaking;
        self.local_level = level;
        if changed {
            self.leaf_only_repaint = false;
            self.notify_speaking_changed(cx);
            return true;
        }
        if self.room_painted && !self.player_fullscreen && (prev_effective - effective).abs() > 0.04
        {
            let c = self.colors();
            let muted = self.controls.muted;
            let notified = self.mic_meter.update(cx, |meter, cx| {
                if meter.sync(effective as f32, muted, c.avatar_bg, c.muted, c.accent) {
                    cx.notify();
                    true
                } else {
                    false
                }
            });
            if notified {
                self.leaf_only_repaint = true;
            }
        }
        false
    }

    #[cfg(test)]
    pub fn test_apply_update(
        &mut self,
        update: VoiceUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.apply_update(update, window, cx)
    }
}

#[cfg(test)]
impl VoicePanel {
    pub fn attempt(&self) -> u64 {
        self.attempt
    }

    pub fn test_palette(&self) -> Palette {
        self.palette
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn error(&self) -> &str {
        &self.error
    }

    pub fn test_controls_muted(&self) -> bool {
        self.controls.muted
    }

    pub fn test_push_to_talk(&self) -> bool {
        self.push_to_talk
    }

    pub fn test_ptt_held(&self) -> bool {
        self.ptt_held
    }

    pub fn test_self_muted(&self) -> bool {
        self.self_muted
    }

    pub fn participant_ids(&self) -> Vec<String> {
        self.participants
            .iter()
            .map(|participant| participant.connection_id.clone())
            .collect()
    }
}

fn playout_display_changed(
    prev: &voxhold_media::mixer::PlayoutStats,
    next: &voxhold_media::mixer::PlayoutStats,
) -> bool {
    prev.running != next.running
        || prev.phase != next.phase
        || prev.underruns != next.underruns
        || prev.dropped != next.dropped
        || prev.limited_blocks != next.limited_blocks
        || prev.limiter_releases != next.limiter_releases
        || prev.reconnects != next.reconnects
        || prev.latency_ms != next.latency_ms
        || (f64::from(prev.level) - f64::from(next.level)).abs() >= 0.005
        || prev.p95_micros.abs_diff(next.p95_micros) >= 20
}
