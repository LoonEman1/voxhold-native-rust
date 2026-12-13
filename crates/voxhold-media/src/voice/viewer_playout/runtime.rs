//! Session-owned viewer audio runtime, 5-attempt `SinkRecovery`,
//! hotplug default-endpoint migration, and no-silent-jump ADM policy.

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use libwebrtc::audio_track::RtcAudioTrack;
use tokio::task::JoinHandle;

use super::{OpenEndpointStereoSink, ViewerPlayout, default_open_endpoint_stereo};
use crate::{
    Event,
    mixer::PlayoutPhase,
    viewer_audio::{StreamAudioConfig, ViewerAudioMode, ViewerAudioSlot},
    voice::{
        Events, Session,
        platform::AdmPlayout,
        playout::{FailureOutcome, SinkRecovery},
        winmm_out::{SwitchFailure, resolve_output},
    },
};

/// Outcome of the no-silent-jump policy when software playout is unavailable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViewerFallbackDecision {
    pub(crate) mode: ViewerAudioMode,
    pub(crate) applied_output: Option<String>,
    pub(crate) adm_enabled: bool,
    pub(crate) audible: bool,
    pub(crate) working: bool,
    pub(crate) track_enabled: bool,
}

/// Decide whether ADM 100% fallback is permitted or audio must remain silent.
/// Never falls back to 100% ADM when `muted` or `percent != 100` unless
/// `allow_adm_100` was explicitly set for the session.
pub(crate) fn apply_failure_policy(
    adm: Option<&dyn AdmPlayout>,
    selected_output: Option<&str>,
    config: StreamAudioConfig,
) -> ViewerFallbackDecision {
    if !config.can_fallback_to_adm() {
        if let Some(adm) = adm {
            adm.adm_set_playout(false);
        }
        return ViewerFallbackDecision {
            mode: ViewerAudioMode::MutedOnFailure,
            applied_output: None,
            adm_enabled: false,
            audible: false,
            working: false,
            track_enabled: false,
        };
    }
    let (applied_output, started) = match adm {
        Some(adm) => {
            let outcome = crate::voice::output::apply_adm_fallback(adm, selected_output, false);
            (outcome.applied, outcome.started)
        }
        None => (None, false),
    };
    ViewerFallbackDecision {
        mode: ViewerAudioMode::Adm100,
        applied_output,
        adm_enabled: true,
        audible: started,
        working: started,
        track_enabled: !config.muted && config.percent > 0,
    }
}

/// Session-owned state for the stream viewer's audio pipeline.
pub(in crate::voice) struct ViewerAudioRuntime {
    pub(in crate::voice) slot: ViewerAudioSlot,
    pub(in crate::voice) mode: ViewerAudioMode,
    pub(in crate::voice) reported: Option<(u64, ViewerAudioMode)>,
    pub(in crate::voice) playout: Option<ViewerPlayout>,
    pub(in crate::voice) suspended: bool,
    pub(in crate::voice) open_sink: Arc<OpenEndpointStereoSink>,
    pub(in crate::voice) recovery: SinkRecovery,
    pub(in crate::voice) arrived: Arc<Mutex<Option<RtcAudioTrack>>>,
    pub(in crate::voice) track: Option<RtcAudioTrack>,
    pub(in crate::voice) task: Option<JoinHandle<()>>,
}

impl ViewerAudioRuntime {
    pub(in crate::voice) fn new(slot: ViewerAudioSlot) -> Self {
        Self {
            slot,
            mode: ViewerAudioMode::Software,
            reported: None,
            playout: None,
            suspended: false,
            open_sink: Arc::new(Box::new(default_open_endpoint_stereo)),
            recovery: SinkRecovery::default(),
            arrived: Arc::new(Mutex::new(None)),
            track: None,
            task: None,
        }
    }
}

impl Drop for ViewerAudioRuntime {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(mut playout) = self.playout.take() {
            playout.revoke_and_stop();
        }
    }
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::voice) fn start_viewer(
        servers: Vec<crate::IceServer>,
        transport_policy: &str,
        output: Option<String>,
        events: &Arc<Events>,
        capture: Arc<crate::voice::CaptureGate>,
        track_notify: Arc<tokio::sync::Notify>,
        video: Arc<crate::video::VideoStore>,
        viewer_audio: ViewerAudioSlot,
    ) -> Result<(Self, ViewerAudioRuntime), &'static str> {
        let controls = crate::Controls {
            output,
            ..crate::Controls::default()
        };
        let mut rt = ViewerAudioRuntime::new(viewer_audio);
        let mut session = Self::build(
            servers,
            transport_policy,
            controls,
            events,
            capture,
            track_notify,
            Some((video, rt.arrived.clone())),
        )?;
        session.adopt_initial_viewer_playout(&mut rt);
        Ok((session, rt))
    }

    fn viewer_adm_allowed(&self) -> bool {
        #[cfg(test)]
        {
            !self.test_no_adm
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    fn viewer_adm(&self) -> &dyn AdmPlayout {
        #[cfg(test)]
        if let Some(adm) = &self.test_adm {
            return adm.as_ref();
        }
        &self.audio
    }

    fn disable_viewer_adm(&self) {
        if self.viewer_adm_allowed() {
            let adm = self.viewer_adm();
            adm.adm_set_playout(false);
        }
    }

    fn report_viewer_audio_mode(
        &self,
        rt: &mut ViewerAudioRuntime,
        events: &Events,
        revision: u64,
        mode: ViewerAudioMode,
    ) {
        if rt.reported != Some((revision, mode)) {
            rt.reported = Some((revision, mode));
            events.push(Event::ViewerAudioMode { revision, mode });
        }
    }

    fn sync_viewer_track_enabled(&self, rt: &ViewerAudioRuntime) {
        let Some(track) = &rt.track else { return };
        let enabled = match rt.mode {
            ViewerAudioMode::Software => rt.playout.is_some(),
            ViewerAudioMode::Adm100 => {
                let cfg = rt.slot.config();
                !cfg.muted && cfg.percent > 0
            }
            ViewerAudioMode::MutedOnFailure => false,
        };
        track.set_enabled(enabled);
    }

    fn attach_viewer_audio_track(&self, rt: &mut ViewerAudioRuntime) {
        if let Some(task) = rt.task.take() {
            task.abort();
        }
        let Some(track) = rt.track.clone() else {
            return;
        };
        if let Some(playout) = &rt.playout {
            track.set_enabled(true);
            rt.task = Some(playout.clip().attach(track, self.runtime.clone()));
        } else {
            self.sync_viewer_track_enabled(rt);
        }
    }

    fn install_viewer_playout(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        playout: ViewerPlayout,
        events: &Events,
        notice: Option<&'static str>,
        initial: bool,
    ) {
        self.disable_viewer_adm();
        let applied = playout.applied();
        let selection_error = playout.selection_error();
        rt.playout = Some(playout);
        rt.mode = ViewerAudioMode::Software;
        rt.recovery.opened();
        if initial {
            self.output.request(applied.clone());
        }
        self.output.confirmed(applied.clone());
        self.controls.output = applied.clone();
        if applied.is_none() {
            self.active_default_output_guid = (self.default_endpoint)(false, false);
        }
        if initial {
            if let Some(message) = selection_error {
                events.push(Event::DeviceError { message });
            }
        } else {
            self.attach_viewer_audio_track(rt);
        }
        events.push(Event::Output {
            applied,
            audible: true,
            working: true,
            error: notice.or(selection_error),
        });
        let revision = rt.slot.revision();
        self.report_viewer_audio_mode(rt, events, revision, ViewerAudioMode::Software);
    }

    /// Initialize viewer stereo software playout or enforce the no-silent-jump policy if opening fails.
    pub(in crate::voice) fn adopt_initial_viewer_playout(&mut self, rt: &mut ViewerAudioRuntime) {
        let events = self.events.clone();
        let selected = self.controls.output.clone();
        match ViewerPlayout::start_with_endpoint(
            selected.as_deref(),
            rt.slot.clone(),
            Arc::new(super::output_devices),
            rt.open_sink.clone(),
            false,
        ) {
            Ok(playout) => self.install_viewer_playout(rt, playout, &events, None, true),
            Err(_) => self.handle_viewer_playout_failure(
                rt,
                &events,
                "Не удалось открыть программный вывод звука трансляции.",
            ),
        }
    }

    fn handle_viewer_playout_failure(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        events: &Events,
        error_message: &'static str,
    ) {
        if let Some(task) = rt.task.take() {
            task.abort();
        }
        if let Some(mut playout) = rt.playout.take() {
            playout.revoke_and_stop();
        }
        rt.recovery.to_adm();
        let snap = rt.slot.snapshot();
        let selected = self
            .output
            .selected
            .clone()
            .or_else(|| self.controls.output.clone());
        let decision = {
            let adm = self.viewer_adm_allowed().then(|| self.viewer_adm());
            apply_failure_policy(adm, selected.as_deref(), snap.config)
        };
        rt.mode = decision.mode;
        match decision.mode {
            ViewerAudioMode::MutedOnFailure => {
                self.output.failed();
                self.output_index = None;
                events.push(Event::Output {
                    applied: None,
                    audible: false,
                    working: false,
                    error: Some(error_message),
                });
            }
            ViewerAudioMode::Adm100 => {
                if decision.working {
                    self.output.confirmed(decision.applied_output.clone());
                    self.controls.output = decision.applied_output.clone();
                    if decision.applied_output.is_none() {
                        self.active_default_output_guid = (self.default_endpoint)(false, false);
                    }
                } else {
                    self.output.failed();
                    self.output_index = None;
                }
                events.push(Event::Output {
                    applied: decision.applied_output,
                    audible: decision.audible,
                    working: decision.working,
                    error: (!decision.working).then_some(error_message),
                });
            }
            ViewerAudioMode::Software => {}
        }
        self.sync_viewer_track_enabled(rt);
        self.report_viewer_audio_mode(rt, events, snap.revision, decision.mode);
    }

    /// Apply a coalesced `ViewerAudioSlot` update without recreating the peer.
    pub(in crate::voice) fn apply_viewer_audio(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        events: &Events,
    ) {
        let snap = rt.slot.snapshot();
        match rt.mode {
            ViewerAudioMode::Software => {
                if let Some(playout) = &rt.playout {
                    playout.wake_config();
                    self.report_viewer_audio_mode(
                        rt,
                        events,
                        snap.revision,
                        ViewerAudioMode::Software,
                    );
                } else if rt.recovery.phase() == PlayoutPhase::AdmFallback {
                    self.handle_viewer_playout_failure(
                        rt,
                        events,
                        "Программный вывод звука трансляции недоступен.",
                    );
                }
            }
            ViewerAudioMode::Adm100 => {
                if !snap.config.can_fallback_to_adm() {
                    self.disable_viewer_adm();
                    rt.mode = ViewerAudioMode::MutedOnFailure;
                    self.output.failed();
                    self.sync_viewer_track_enabled(rt);
                    self.report_viewer_audio_mode(
                        rt,
                        events,
                        snap.revision,
                        ViewerAudioMode::MutedOnFailure,
                    );
                } else {
                    self.sync_viewer_track_enabled(rt);
                    self.report_viewer_audio_mode(
                        rt,
                        events,
                        snap.revision,
                        ViewerAudioMode::Adm100,
                    );
                }
            }
            ViewerAudioMode::MutedOnFailure => {
                if snap.config.can_fallback_to_adm() {
                    self.handle_viewer_playout_failure(
                        rt,
                        events,
                        "Программный вывод звука трансляции недоступен.",
                    );
                } else {
                    self.sync_viewer_track_enabled(rt);
                    self.report_viewer_audio_mode(
                        rt,
                        events,
                        snap.revision,
                        ViewerAudioMode::MutedOnFailure,
                    );
                }
            }
        }
    }

    /// Attach a remote viewer audio track delivered on the WebRTC callback.
    pub(in crate::voice) fn pump_viewer_tracks(&self, rt: &mut ViewerAudioRuntime) {
        let Some(track) = rt.arrived.lock().ok().and_then(|mut s| s.take()) else {
            return;
        };
        rt.track = Some(track);
        self.attach_viewer_audio_track(rt);
    }

    /// Release the viewer sink across system suspend without falling back to 100% ADM.
    pub(in crate::voice) fn suspend_viewer_playout(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        events: &Events,
    ) {
        rt.suspended = true;
        if let Some(task) = rt.task.take() {
            task.abort();
        }
        if let Some(mut playout) = rt.playout.take() {
            playout.revoke_and_stop();
        }
        self.disable_viewer_adm();
        self.sync_viewer_track_enabled(rt);
        events.push(Event::Output {
            applied: self.output.applied.clone(),
            audible: false,
            working: false,
            error: None,
        });
    }

    /// Reopen the viewer sink after resume under the same software/no-silent-jump policy.
    pub(in crate::voice) fn resume_viewer_playout(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        events: &Events,
    ) {
        rt.suspended = false;
        self.device_check = Instant::now() - std::time::Duration::from_secs(2);
        match rt.mode {
            ViewerAudioMode::Software => {
                rt.recovery.reset_for_resume(Instant::now());
                self.tick_viewer_playout(rt, events);
            }
            ViewerAudioMode::Adm100 => {
                self.handle_viewer_playout_failure(
                    rt,
                    events,
                    "Не удалось открыть программный вывод звука трансляции.",
                );
            }
            ViewerAudioMode::MutedOnFailure => {
                self.sync_viewer_track_enabled(rt);
            }
        }
    }

    /// Periodic sink health check and 5-attempt `SinkRecovery` driver for the
    /// viewer playout thread (resilient across transient Bluetooth A2DP<->HFP switches).
    pub(in crate::voice) fn tick_viewer_playout(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        events: &Events,
    ) {
        if rt.suspended || rt.mode != ViewerAudioMode::Software {
            return;
        }
        let now = Instant::now();
        if let Some(playout) = &rt.playout {
            if playout.running() {
                if rt.recovery.phase() == PlayoutPhase::Unstable && playout.stable(now) {
                    rt.recovery.mark_stable();
                }
                return;
            }
            if let Some(task) = rt.task.take() {
                task.abort();
            }
            if let Some(mut old) = rt.playout.take() {
                old.revoke_and_stop();
            }
            if rt.recovery.sink_died(now) == FailureOutcome::AdmFallback {
                self.handle_viewer_playout_failure(
                    rt,
                    events,
                    "Воспроизведение звука трансляции остановилось.",
                );
            } else {
                events.push(Event::DeviceError {
                    message: "Воспроизведение звука трансляции остановилось; восстанавливаем.",
                });
            }
            return;
        }
        if !rt.recovery.due(now) {
            return;
        }
        let selected = self
            .output
            .selected
            .clone()
            .or_else(|| self.output.applied.clone())
            .or_else(|| self.controls.output.clone());
        match ViewerPlayout::start_with_endpoint(
            selected.as_deref(),
            rt.slot.clone(),
            Arc::new(super::output_devices),
            rt.open_sink.clone(),
            false,
        ) {
            Ok(playout) => self.install_viewer_playout(rt, playout, events, None, false),
            Err(_) => {
                if rt.recovery.record_failure(now) == FailureOutcome::AdmFallback {
                    self.handle_viewer_playout_failure(
                        rt,
                        events,
                        "Воспроизведение звука трансляции остановилось.",
                    );
                } else {
                    events.push(Event::DeviceError {
                        message: "Не удалось восстановить звук трансляции; повторяем.",
                    });
                }
            }
        }
    }

    /// Hot-unplug and default-endpoint migration check for the viewer output device.
    pub(in crate::voice) fn check_viewer_devices(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        events: &Events,
    ) {
        let gen_now = (self.default_endpoint_gen)();
        let gen_changed = gen_now != self.endpoint_gen;
        if !gen_changed && self.device_check.elapsed() < std::time::Duration::from_secs(1) {
            return;
        }
        self.endpoint_gen = gen_now;
        self.device_check = Instant::now();
        let Some(id) = self.output.applied.clone().filter(|id| !id.is_empty()) else {
            if let Some(next_guid) =
                (self.default_endpoint)(false, false).filter(|guid| !guid.is_empty())
            {
                if self.active_default_output_guid.as_deref() != Some(next_guid.as_str()) {
                    match rt.mode {
                        ViewerAudioMode::Software => {
                            if let Some(playout) = &mut rt.playout {
                                if playout.reopen_default().is_ok() {
                                    self.active_default_output_guid = Some(next_guid);
                                    rt.recovery.opened();
                                    events.push(Event::Output {
                                        applied: None,
                                        audible: true,
                                        working: true,
                                        error: None,
                                    });
                                }
                            }
                        }
                        ViewerAudioMode::Adm100 => {
                            self.handle_viewer_playout_failure(
                                rt,
                                events,
                                "Устройство воспроизведения изменилось.",
                            );
                        }
                        ViewerAudioMode::MutedOnFailure => {}
                    }
                }
            }
            return;
        };
        match rt.mode {
            ViewerAudioMode::Software if rt.playout.is_some() && resolve_output(&id).is_none() => {
                self.switch_viewer_output(
                    rt,
                    None,
                    events,
                    Some("Устройство воспроизведения отключено, используется системное."),
                );
            }
            ViewerAudioMode::Adm100 if self.audio.resolve(&id, false).is_none() => {
                self.handle_viewer_playout_failure(
                    rt,
                    events,
                    "Устройство воспроизведения отключено.",
                );
            }
            _ => {}
        }
    }

    /// Switch the viewer playout endpoint, recovering back to `Software` when in `Adm100` or `MutedOnFailure`.
    pub(in crate::voice) fn switch_viewer_output(
        &mut self,
        rt: &mut ViewerAudioRuntime,
        output: Option<String>,
        events: &Events,
        unplug_notice: Option<&'static str>,
    ) {
        if rt.playout.is_some() && !self.output.needs_switch(&output) {
            return;
        }
        self.output.request(output.clone());
        self.controls.output = output.clone();
        let target = output.as_deref().filter(|id| !id.is_empty());
        if let Some(playout) = &mut rt.playout {
            match playout.switch_sink(target) {
                Ok(applied) => {
                    rt.recovery.opened();
                    self.output.confirmed(applied.clone());
                    self.controls.output = applied.clone();
                    if applied.is_none() {
                        self.active_default_output_guid = (self.default_endpoint)(false, false);
                    }
                    events.push(Event::Output {
                        applied,
                        audible: true,
                        working: true,
                        error: unplug_notice,
                    });
                    let revision = rt.slot.revision();
                    self.report_viewer_audio_mode(rt, events, revision, ViewerAudioMode::Software);
                }
                Err(err) => {
                    let audible = playout.running();
                    let applied = self.output.applied.clone();
                    if audible {
                        self.output.confirmed(applied.clone());
                    } else {
                        self.output.failed();
                        self.output_index = None;
                    }
                    let reason = match err {
                        SwitchFailure::Resolve(msg) => Some(msg),
                        SwitchFailure::Open(_) => None,
                    };
                    let error = reason.or(Some(if audible {
                        "Не удалось переключить устройство воспроизведения, прежнее работает."
                    } else {
                        "Не удалось переключить звук и восстановить прежнее устройство."
                    }));
                    events.push(Event::Output {
                        applied,
                        audible,
                        working: audible,
                        error,
                    });
                }
            }
            return;
        }
        match ViewerPlayout::start_with_endpoint(
            target,
            rt.slot.clone(),
            Arc::new(super::output_devices),
            rt.open_sink.clone(),
            true,
        ) {
            Ok(playout) => self.install_viewer_playout(rt, playout, events, unplug_notice, false),
            Err(_) if rt.mode == ViewerAudioMode::Software => {
                if rt.recovery.record_failure(Instant::now()) == FailureOutcome::AdmFallback {
                    self.handle_viewer_playout_failure(
                        rt,
                        events,
                        unplug_notice
                            .unwrap_or("Не удалось переключить устройство воспроизведения."),
                    );
                } else {
                    self.output.failed();
                    self.output_index = None;
                    events.push(Event::Output {
                        applied: None,
                        audible: false,
                        working: false,
                        error: Some(unplug_notice.unwrap_or(
                            "Не удалось переключить устройство воспроизведения; повторяем.",
                        )),
                    });
                }
            }
            Err(_) => self.handle_viewer_playout_failure(
                rt,
                events,
                unplug_notice.unwrap_or("Не удалось переключить устройство воспроизведения."),
            ),
        }
    }

    /// Legacy `Command::ViewOutput` path for non-viewer sessions.
    pub(in crate::voice) fn apply_legacy_view_output(
        &mut self,
        output: Option<String>,
        events: &Events,
    ) {
        if !self.output.needs_switch(&output) {
            return;
        }
        self.output.request(output.clone());
        self.controls.output = output.clone();
        let result = match &output {
            Some(id) if !id.is_empty() => self.switch_device(id, false, events),
            _ => self.switch_device("", false, events),
        };
        if result.switched || result.audible {
            self.output.confirmed(result.applied.clone());
        } else {
            self.output.failed();
            self.output_index = None;
        }
        if result.switched {
            self.controls.output = result.applied.clone();
        }
        let error = (!result.switched).then(|| {
            result.reason.unwrap_or(if result.audible {
                "Не удалось переключить устройство воспроизведения, прежнее работает."
            } else {
                "Не удалось переключить звук и восстановить прежнее устройство."
            })
        });
        events.push(Event::Output {
            applied: result.applied,
            audible: result.audible,
            working: result.switched || result.audible,
            error,
        });
    }
}
