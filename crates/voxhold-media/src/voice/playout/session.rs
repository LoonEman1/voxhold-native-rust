//! Session-side playout recovery and control.
//!
//! Split from playout.rs so the sink/mixer mechanics and the session state
//! machine stay separately reviewable and each file stays under the size limit.

use super::*;

/// Whether one receiver is audible on the ADM fallback. The room percentage in
/// `controls.output_gain` is deliberately not read: the ADM has no numeric bus
/// gain, so only the real mute/deafen flags and a zeroed participant gain may
/// close the track. The stored value belongs to the software mixer.
pub(super) fn adm_track_enabled(controls: &Controls, source: Source) -> bool {
    let gain = if controls.deafened {
        0.0
    } else {
        source.gain.clamp(0.0, 2.0)
    };
    !source.muted && gain > 0.0
}

impl Session {
    pub(in crate::voice) fn adm_calls_allowed(&self) -> bool {
        #[cfg(test)]
        {
            !self.test_no_adm
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    fn adm_playout(&self) -> &dyn platform::AdmPlayout {
        #[cfg(test)]
        {
            if let Some(adm) = &self.test_adm {
                return adm.as_ref();
            }
        }
        &self.audio
    }

    /// Apply the selected output to the ADM and start it. The returned outcome
    /// is also written to the session state so a fallback/resume cannot keep
    /// claiming a selected device that did not actually start.
    ///
    /// Retry limitation: the applied outcome replaces `output.selected`. If a
    /// selected start fails and no working default exists, `selected` becomes
    /// `None`, so Resume will not retry that request by itself. The panel keeps
    /// the requested string and a later explicit State can retry it.
    pub(in crate::voice) fn apply_adm_output(
        &mut self,
        selected: Option<&str>,
    ) -> crate::voice::output::AdmFallbackOutcome {
        let outcome = if self.adm_calls_allowed() {
            crate::voice::output::apply_adm_fallback(self.adm_playout(), selected, true)
        } else {
            Default::default()
        };
        self.output.request(outcome.applied.clone());
        if outcome.started {
            self.output.confirmed(outcome.applied.clone());
            if outcome.applied.is_none() {
                let communications = self.viewer.is_none();
                self.active_default_output_guid = (self.default_endpoint)(false, communications);
            }
        } else {
            // A failed start is not a working applied endpoint, even when the
            // request itself will be retried later.
            self.output.failed();
        }
        self.controls.output = outcome.applied.clone();
        outcome
    }

    /// Adopt the sink opened by the constructor. Every initial sink enters the
    /// same `Opening → Unstable` proof window as a reopened one; otherwise a
    /// normal call never reaches `Stable` and never clears the budget.
    /// `Session::new` calls this right after it opens the sink, and the media
    /// tests call it on a headless session, so the regression "the first sink
    /// bypasses the recovery machine" is covered by the media tests instead of
    /// a manual field write in the test.
    pub(crate) fn adopt_initial_playout(mut self, playout: Option<Playout>) -> Self {
        if let Some(playout) = playout {
            let selection_error = playout.selection_error();
            let applied = playout.applied();
            self.playout = Some(playout);
            self.software_playout = true;
            self.playout_mode = PlayoutMode::Software;
            if self.adm_calls_allowed() {
                self.adm_playout().adm_set_playout(false);
            }
            self.playout_attempts.opened();
            self.last_playout_report = std::time::Instant::now() - Duration::from_secs(1);
            let events = self.events.clone();
            if let Some(message) = selection_error {
                // The saved endpoint is gone or ambiguous: the default is
                // audible, but the preference and the report must no longer
                // claim the saved device. The resolver's specific reason is
                // preserved so duplicate names ask for a re-selection.
                self.output.request(applied.clone());
                self.output.confirmed(applied.clone());
                self.controls.output = applied.clone();
                events.push(Event::DeviceError { message });
                events.push(Event::Output {
                    applied,
                    audible: true,
                    working: true,
                    error: Some(message),
                });
            } else {
                // Even a clean join reports the endpoint that is actually
                // playing, so a legacy saved id can be replaced in the UI.
                self.controls.output = applied.clone();
                events.push(Event::Output {
                    applied,
                    audible: true,
                    working: true,
                    error: None,
                });
            }
            self.attach_all_tracks();
        }
        self.apply_audio_controls();
        self
    }

    /// Feed the current bus gain and per-source gains/mutes to the mixer. A
    /// full snapshot is stored as one last-value slot, so a busy frame channel
    /// cannot lose it.
    pub(crate) fn push_playout_state(&self) {
        let Some(playout) = &self.playout else {
            return;
        };
        let bus = if self.controls.deafened {
            0.0
        } else {
            self.controls.output_gain.unwrap_or(1.0).clamp(0.0, 2.0)
        };
        let sources = self
            .sources
            .iter()
            .map(|(id, source)| (id.clone(), *source))
            .collect::<Vec<_>>();
        playout.set_state(MixState { bus, sources });
    }

    /// Fill the counters that belong to the session rather than the mixer: the
    /// audio receiver inventory and the live attachment tasks. Only the room
    /// software path is instrumented here; the viewer and publisher have their
    /// own pipelines and do not feed these counters. `TrackSet` deduplicates by
    /// track id, so a second *audible* copy of one track cannot be inferred from
    /// these numbers alone.
    pub(crate) fn path_report(&self, mut stats: PlayoutStats) -> PlayoutStats {
        let receivers = self
            .peer
            .receivers()
            .iter()
            .filter(|receiver| matches!(receiver.track(), Some(MediaStreamTrack::Audio(_))))
            .count();
        let attachments = self
            .playout_tracks
            .lock()
            .map(|tracks| tracks.len())
            .unwrap_or(0);
        stats.receivers = u16::try_from(receivers).unwrap_or(u16::MAX);
        stats.attachments = u16::try_from(attachments).unwrap_or(u16::MAX);
        stats
    }

    /// Switch the software sink. The new device is opened before the old sink
    /// is replaced; a failure leaves the previous audible path in place. A
    /// successful switch is only an open: the new device starts its own
    /// `Unstable` proof window, and the report says so immediately instead of
    /// keeping the previous device's `Stable` phase.
    pub(crate) fn switch_playout(&mut self, id: &str, events: &Events) -> SwitchResult {
        let Some(playout) = &self.playout else {
            return SwitchResult {
                switched: false,
                audible: false,
                applied: self.output.applied.clone(),
                reason: None,
            };
        };
        let target = (!id.is_empty()).then(|| id.to_owned());
        let opened = self.output.applied.clone();
        if self.output.working {
            // Every PTT/mute/settings `State` carries the saved string. A
            // legacy `index:name` resolves to the endpoint already playing;
            // that must not reopen and reset the same sink.
            match playout.resolve(target.as_deref()) {
                Ok(applied) if applied == self.output.applied => {
                    return SwitchResult {
                        switched: true,
                        audible: playout.running(),
                        applied,
                        reason: None,
                    };
                }
                Ok(_) => {}
                Err(reason) => {
                    return SwitchResult {
                        switched: false,
                        audible: playout.running(),
                        applied: opened,
                        reason: Some(reason),
                    };
                }
            }
        }
        let switched = self
            .playout
            .as_mut()
            .expect("the playout was checked above")
            .switch_sink(target.as_deref());
        match switched {
            Ok(applied) => {
                // The old sink's age and written blocks must not carry over to
                // the device that was just opened.
                self.playout_attempts.opened();
                self.last_playout_report = std::time::Instant::now();
                if applied.is_none() {
                    self.active_default_output_guid =
                        (self.default_endpoint)(false, self.viewer.is_none());
                }
                if let Some(playout) = &self.playout {
                    let mut stats = playout.stats();
                    stats.phase = PlayoutPhase::Unstable;
                    stats.reconnects = self.playout_reconnects;
                    // The worker installs and resets the new sink slightly
                    // later; at this instant it has accepted nothing, so the
                    // report must not carry the old device's proof.
                    stats.blocks_written = 0;
                    events.push(Event::Playout(self.path_report(stats)));
                }
                SwitchResult {
                    switched: true,
                    audible: true,
                    applied,
                    reason: None,
                }
            }
            Err(winmm_out::SwitchFailure::Resolve(reason)) => SwitchResult {
                switched: false,
                audible: self.playout.as_ref().is_some_and(Playout::running),
                applied: opened,
                reason: Some(reason),
            },
            Err(winmm_out::SwitchFailure::Open(_)) => SwitchResult {
                switched: false,
                audible: self.playout.as_ref().is_some_and(Playout::running),
                applied: opened,
                reason: None,
            },
        }
    }

    /// Release the sink on suspend. The room is silent until a resume; the UI
    /// is told immediately that the mixer no longer runs.
    pub(crate) fn suspend_playout(&mut self, events: &Events) {
        self.playout_suspended = true;
        if let Some(mut playout) = self.playout.take() {
            self.detach_playout_tracks();
            playout.revoke_and_stop();
        }
        self.report_audio(events);
    }

    /// Reopen the room sink after a resume. A failure is not final: the retry
    /// ladder is driven by `tick_playout`, and after the budget the session
    /// moves to the ADM fallback instead of staying silent.
    pub(crate) fn resume_playout(&mut self, events: &Events) {
        self.playout_suspended = false;
        let now = std::time::Instant::now();
        if !self.software_playout {
            // The platform path owns playout on this session; force the normal
            // device poll instead of opening a second sink.
            self.device_check = now - Duration::from_secs(2);
            self.check_devices(events);
            return;
        }
        if self.playout_mode == PlayoutMode::AdmFallback {
            // The mixer budget was already spent. Reopening it while the ADM
            // plays would duplicate the room; only the ADM path is restored,
            // and its real PCM progress is checked by the watchdog tick.
            self.adm_playout_started_at = now;
            self.adm_playout_duration = None;
            self.adm_playout_progress_at = now;
            let selected = self
                .output
                .selected
                .clone()
                .or_else(|| self.controls.output.clone())
                .filter(|id| !id.is_empty());
            let outcome = self.apply_adm_output(selected.as_deref());
            self.report_audio(events);
            events.push(Event::Output {
                applied: outcome.applied,
                audible: outcome.started,
                working: outcome.started,
                error: (!outcome.started)
                    .then_some("Системное воспроизведение комнаты не восстановлено после сна."),
            });
            if !outcome.started {
                events.push(Event::DeviceError {
                    message: "Системное воспроизведение комнаты не восстановлено после сна.",
                });
            }
            return;
        }
        if self.playout.as_ref().is_some_and(Playout::running) {
            self.push_playout_state();
            return;
        }
        if let Some(mut old) = self.playout.take() {
            self.detach_playout_tracks();
            old.revoke_and_stop();
        }
        self.playout_attempts.reset_for_resume(now);
        if !self.attempt_software_playout(events, RecoveryCause::Resume) {
            // The retry ladder owns the next attempt; the UI must stop saying
            // that the mixer applies gain in the meantime.
            self.report_audio(events);
        }
    }

    /// Periodic sink health and retry driver. Called from the media tick, not
    /// from the UI, and never busy-loops: every transition is counted once.
    pub(crate) fn tick_playout(&mut self, events: &Events) {
        let now = std::time::Instant::now();
        self.prune_playout_tracks();
        match self.playout_mode {
            PlayoutMode::Software => {
                if self.playout_suspended {
                    return;
                }
                if let Some(playout) = &self.playout {
                    if playout.running() {
                        if self.playout_attempts.phase() == PlayoutPhase::Unstable
                            && playout.stable(now)
                        {
                            // Only proof of stability clears the shared budget.
                            self.playout_attempts.mark_stable();
                        }
                        if self.last_playout_report.elapsed() >= REPORT_INTERVAL {
                            self.last_playout_report = now;
                            let mut stats = playout.stats();
                            stats.reconnects = self.playout_reconnects;
                            stats.phase = self.playout_attempts.phase();
                            events.push(Event::Playout(self.path_report(stats)));
                        }
                        return;
                    }
                    // Final truthful report: the sink is gone, so the settings
                    // line must not keep the last "stable" snapshot.
                    let mut stats = playout.stats();
                    stats.running = false;
                    stats.phase = PlayoutPhase::Opening;
                    stats.reconnects = self.playout_reconnects;
                    events.push(Event::Playout(self.path_report(stats)));
                    // The sink opened but died before proving stability. This
                    // is one state transition: one failure, one message, no
                    // reattach and no immediate reopen.
                    if let Some(mut old) = self.playout.take() {
                        self.detach_playout_tracks();
                        old.revoke_and_stop();
                    }
                    let outcome = self.playout_attempts.sink_died(now);
                    if outcome == FailureOutcome::AdmFallback {
                        self.engage_adm_fallback(events, RecoveryCause::Sink);
                        return;
                    }
                    events.push(Event::DeviceError {
                        message: "Воспроизведение комнаты остановилось; восстанавливаем.",
                    });
                    self.report_audio(events);
                }
                if !self.playout_attempts.due(now) {
                    return;
                }
                self.attempt_software_playout(events, RecoveryCause::Sink);
            }
            PlayoutMode::AdmFallback => {
                if self.playout_suspended || !self.adm_calls_allowed() {
                    return;
                }
                if !self.adm_retry.due(now) {
                    return;
                }
                self.adm_retry.schedule(now, ADM_RETRY);
                if self.adm_playout_healthy(now) {
                    return;
                }
                // Initialized is not proof of PCM: restart a platform path that
                // stopped delivering played samples.
                if self.audio.running(false) {
                    let _ = self.audio.stop(false);
                }
                self.audio.set_playout(true);
                let started = self.audio.start(false);
                self.adm_playout_started_at = now;
                self.adm_playout_duration = None;
                self.adm_playout_progress_at = now;
                self.report_audio(events);
                events.push(Event::DeviceError {
                    message: if started {
                        "Системный ADM не отдаёт PCM; перезапускаем воспроизведение."
                    } else {
                        "Системное воспроизведение комнаты не восстановлено; повторяем."
                    },
                });
            }
        }
    }

    /// The ADM path is healthy only while its cumulative played duration moves.
    /// A startup grace covers the first stats report, exactly as the capture
    /// watchdog does.
    fn adm_playout_healthy(&self, now: std::time::Instant) -> bool {
        adm_playout_ok(
            self.audio.running(false),
            self.has_inbound_audio(),
            now.duration_since(self.adm_playout_started_at),
            self.adm_playout_duration.is_some(),
            self.adm_playout_progress_at.elapsed(),
        )
    }

    fn has_inbound_audio(&self) -> bool {
        self.peer
            .receivers()
            .iter()
            .any(|receiver| matches!(receiver.track(), Some(MediaStreamTrack::Audio(_))))
    }

    /// One bounded open attempt. A successful open is not yet a recovery: it
    /// moves to `Unstable` and the health tick proves it before the budget is
    /// cleared. Failures schedule the next attempt or move to the ADM fallback.
    pub(crate) fn attempt_software_playout(
        &mut self,
        events: &Events,
        cause: RecoveryCause,
    ) -> bool {
        let now = std::time::Instant::now();
        let device = self
            .output
            .selected
            .clone()
            .or_else(|| self.output.applied.clone())
            .or_else(|| self.controls.output.clone());
        match open_sink_endpoint(
            &self.playout_open,
            device.as_deref(),
            &mut self.playout_attempts,
            now,
        ) {
            Ok(playout) => {
                let applied = playout.applied();
                let selection_error = playout.selection_error();
                self.playout = Some(playout);
                self.playout_mode = PlayoutMode::Software;
                if self.adm_calls_allowed() {
                    self.adm_playout().adm_set_playout(false);
                }
                self.playout_reconnects = self.playout_reconnects.saturating_add(1);
                if let Some(message) = selection_error {
                    // The saved endpoint is gone or ambiguous. Keep the default
                    // audible, but stop claiming the old device: persist the
                    // applied choice so the next resume does not retry it.
                    self.output.request(applied.clone());
                    self.output.confirmed(applied.clone());
                    self.controls.output = applied.clone();
                    events.push(Event::Output {
                        applied,
                        audible: true,
                        working: true,
                        error: Some(message),
                    });
                } else {
                    self.output.confirmed(applied.clone());
                    self.controls.output = applied.clone();
                    if applied.is_none() {
                        self.active_default_output_guid =
                            (self.default_endpoint)(false, self.viewer.is_none());
                    }
                    events.push(Event::Output {
                        applied,
                        audible: true,
                        working: true,
                        error: None,
                    });
                }
                self.attach_all_tracks();
                self.push_playout_state();
                self.report_audio(events);
                if let Some(playout) = &self.playout {
                    let mut stats = playout.stats();
                    stats.reconnects = self.playout_reconnects;
                    stats.phase = PlayoutPhase::Unstable;
                    events.push(Event::Playout(self.path_report(stats)));
                }
                events.push(Event::DeviceError {
                    message: match cause {
                        RecoveryCause::Resume => {
                            "Звук комнаты открыт после сна; проверяем стабильность."
                        }
                        RecoveryCause::Sink => "Микшер открыт заново; проверяем стабильность.",
                    },
                });
                true
            }
            Err(FailureOutcome::Retry(_)) => {
                events.push(Event::DeviceError {
                    message: match cause {
                        RecoveryCause::Resume => "Не удалось возобновить звук комнаты; повторяем.",
                        RecoveryCause::Sink => "Не удалось восстановить микшер комнаты; повторяем.",
                    },
                });
                false
            }
            Err(FailureOutcome::AdmFallback) => {
                self.engage_adm_fallback(events, cause);
                false
            }
        }
    }

    /// The software mixer exhausted its budget. Re-enable the platform playout
    /// and tell the UI that only mute is applied from now on.
    fn engage_adm_fallback(&mut self, events: &Events, cause: RecoveryCause) {
        self.playout_mode = PlayoutMode::AdmFallback;
        self.playout_attempts.to_adm();
        self.detach_playout_tracks();
        if let Some(mut old) = self.playout.take() {
            old.revoke_and_stop();
        }
        // The ADM fallback must play the selected output when it still exists;
        // otherwise it plays the Windows default and reports that honestly.
        let selected = self
            .output
            .selected
            .clone()
            .or_else(|| self.controls.output.clone())
            .filter(|id| !id.is_empty());
        let outcome = self.apply_adm_output(selected.as_deref());
        let applied = outcome.applied;
        let started = outcome.started;
        let now = std::time::Instant::now();
        self.adm_retry.schedule(now, ADM_RETRY);
        self.adm_playout_started_at = now;
        self.adm_playout_duration = None;
        self.adm_playout_progress_at = now;
        self.apply_audio_controls();
        self.report_audio(events);
        // The UI must drop the stale mixer snapshot: there is no live post-mix
        // meter or gain on the ADM path.
        events.push(Event::Playout(self.path_report(PlayoutStats {
            running: false,
            phase: PlayoutPhase::AdmFallback,
            reconnects: self.playout_reconnects,
            ..PlayoutStats::default()
        })));
        events.push(Event::Output {
            applied: applied.clone(),
            audible: started,
            working: started,
            error: (!started).then_some(
                "Микшер и системное воспроизведение не восстановились; звук комнаты недоступен.",
            ),
        });
        events.push(Event::DeviceError {
            message: match (cause, started) {
                (_, false) => {
                    "Микшер и системное воспроизведение не восстановились; звук комнаты недоступен."
                }
                (RecoveryCause::Resume, true) => {
                    "Микшер не восстановился после сна; звук комнаты идёт через системный ADM без усиления участников."
                }
                (RecoveryCause::Sink, true) => {
                    "Микшер не восстановился; звук комнаты идёт через системный ADM без усиления участников."
                }
            },
        });
    }

    fn detach_playout_tracks(&mut self) {
        if let Ok(mut tracks) = self.playout_tracks.lock() {
            tracks.detach();
        }
    }

    /// A finished track task is not kept forever; the next arrival or mixer
    /// swap would otherwise reattach a track that already ended. Also prune
    /// dead track IDs from `Session::sources` and `Session::speaking` so
    /// `SourcePool` returns to idle pacing and long calls with >64 track
    /// rotations never mute the 65th speaker.
    fn prune_playout_tracks(&mut self) {
        self.prune_dead_sources();
    }

    pub(crate) fn prune_dead_sources(&mut self) {
        let mut live_ids: std::collections::HashSet<String> = self
            .peer
            .receivers()
            .into_iter()
            .filter_map(|receiver| match receiver.track() {
                Some(MediaStreamTrack::Audio(track)) if track.state() == RtcTrackState::Live => {
                    Some(track.id())
                }
                _ => None,
            })
            .collect();
        if let Ok(mut tracks) = self.playout_tracks.lock() {
            let ended = tracks.prune();
            live_ids.extend(tracks.active_ids());
            for id in ended {
                live_ids.remove(&id);
            }
        }
        let before = self.sources.len();
        self.sources.retain(|id, _| live_ids.contains(id));
        self.speaking.retain(|id, _| live_ids.contains(id));
        if self.sources.len() != before {
            self.push_playout_state();
        }
    }

    /// Attach a receiver announced by `on_track` to the mixer that is current
    /// now. Called from the media worker, never from the WebRTC callback
    /// thread, so a late participant is not bound to the entry-time playout.
    pub(crate) fn pump_track_arrivals(&mut self) {
        let Some(playout) = self.playout.as_ref() else {
            return;
        };
        if let Ok(mut tracks) = self.playout_tracks.lock() {
            tracks.pump(playout, &self.runtime);
        }
    }

    /// Queue an arrival without the WebRTC callback, which needs a real peer.
    #[cfg(test)]
    pub(crate) fn test_offer_track(&self, track_id: &str, track: RtcAudioTrack) {
        if let Ok(mut tracks) = self.playout_tracks.lock() {
            tracks.offer(track_id.to_owned(), track);
        }
    }

    /// Drive the production reattach path from a test after injecting a remote
    /// receiver inventory, so the diagnostic counters can be asserted.
    #[cfg(test)]
    pub(crate) fn test_attach_all_tracks(&mut self) {
        self.attach_all_tracks();
    }

    /// Close the old mixer's attachment tasks and attach every active track to
    /// the new playout exactly once. Receivers that never reached `on_track`
    /// are offered first, so the swap cannot drop the last audible track.
    fn attach_all_tracks(&mut self) {
        let Some(playout) = self.playout.as_ref() else {
            return;
        };
        // The receiver list is an FFI call and the reattach rebuilds the mixer;
        // neither may run while the WebRTC callback thread waits for this lock.
        let receivers: Vec<(String, RtcAudioTrack)> = self
            .peer
            .receivers()
            .into_iter()
            .filter_map(|receiver| match receiver.track() {
                Some(MediaStreamTrack::Audio(track)) => Some((track.id(), track)),
                _ => None,
            })
            .collect();
        if let Ok(mut tracks) = self.playout_tracks.lock() {
            for (id, track) in receivers {
                tracks.offer(id, track);
            }
            tracks.reattach(playout, &self.runtime);
        }
    }
}

impl Session {
    pub(crate) fn apply_audio_controls(&mut self) {
        if self.playout.is_some() {
            // The software mixer owns the gain and the local mute; the remote
            // track stays enabled so its sink keeps receiving decoded PCM.
            self.push_playout_state();
            return;
        }
        // Without the software mixer the pinned wrapper exposes no numeric
        // gain. The stored room percentage belongs to the mixer and the UI, so
        // only the real mute/deafen flags (and a zeroed participant gain) may
        // close a receiver. Sending `None`/0 % must not silence the ADM.
        for receiver in self.peer.receivers() {
            if let Some(MediaStreamTrack::Audio(track)) = receiver.track() {
                let id = track.id();
                let source = self.sources.get(&id).copied().unwrap_or_default();
                track.set_enabled(adm_track_enabled(&self.controls, source));
            }
        }
    }

    /// Effective gain of one receiver as the mixer sees it.
    #[allow(dead_code)]
    pub fn gain_for_track(&self, track_id: &str) -> f64 {
        let source = self.sources.get(track_id).copied().unwrap_or_default();
        if source.muted { 0.0 } else { source.gain }
    }

    /// True only while the software sink is actually open. The UI must use this
    /// rather than the start-of-session `AppliedAudio` flag.
    pub(crate) fn software_mixer_active(&self) -> bool {
        self.playout_mode == PlayoutMode::Software
            && self.playout.as_ref().is_some_and(Playout::running)
    }

    /// True when the session owns the software path (avoids the ADM device
    /// check racing the retry ladder).
    pub(crate) fn software_playout_mode(&self) -> bool {
        self.playout_mode == PlayoutMode::Software && self.software_playout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The output percentage is a software-mixer value. On the ADM path only
    /// the real mute/deafen state may close a receiver, and a zero percentage
    /// must not silence the room.
    #[test]
    fn the_adm_path_ignores_the_room_percentage_but_keeps_mute_real() {
        let source = Source {
            gain: 1.0,
            muted: false,
        };
        for output_gain in [None, Some(0.0), Some(0.5), Some(1.5), Some(2.0)] {
            let controls = Controls {
                output_gain,
                ..Controls::default()
            };
            assert!(
                adm_track_enabled(&controls, source),
                "output_gain {output_gain:?} is not applied by the ADM"
            );
        }
        let deafened = Controls {
            deafened: true,
            ..Controls::default()
        };
        assert!(
            !adm_track_enabled(&deafened, source),
            "deafen still closes the ADM room"
        );
        assert!(
            !adm_track_enabled(
                &Controls::default(),
                Source {
                    muted: true,
                    ..source
                }
            ),
            "a local or server mute stays real on the ADM"
        );
        assert!(
            !adm_track_enabled(
                &Controls::default(),
                Source {
                    gain: 0.0,
                    ..source
                }
            ),
            "a participant at 0 % is silence in both paths"
        );
    }
}
