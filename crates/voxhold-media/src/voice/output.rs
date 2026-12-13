//! Output-device state kept apart from the confirmed playout path.

use super::*;
use crate::mixer::PlayoutPhase;

#[derive(Clone, Debug)]
pub(super) struct SwitchResult {
    pub(super) switched: bool,
    /// Whether the previous (or default) path was restored after a failure.
    pub(super) audible: bool,
    /// Device id that is actually open after the attempt. `None` means the
    /// Windows default endpoint. This is the applied value, not the request.
    pub(super) applied: Option<String>,
    /// Specific resolution failure (duplicate name, missing device) so the
    /// notice can ask for a re-selection instead of saying "unavailable".
    pub(super) reason: Option<&'static str>,
}

/// Selected output, confirmed endpoint and whether playout is actually known
/// to be running. A failed request never becomes an applied value, so the same
/// preference can be retried after a full rollback.
#[derive(Clone, Debug, Default)]
pub(super) struct OutputState {
    pub(super) selected: Option<String>,
    pub(super) applied: Option<String>,
    pub(super) working: bool,
}

impl OutputState {
    pub(super) fn new(selected: Option<String>) -> Self {
        Self {
            applied: selected.clone(),
            selected,
            working: true,
        }
    }

    pub(super) fn needs_switch(&self, requested: &Option<String>) -> bool {
        self.selected != *requested || self.applied != *requested || !self.working
    }

    pub(super) fn request(&mut self, requested: Option<String>) {
        self.selected = requested;
    }

    pub(super) fn confirmed(&mut self, applied: Option<String>) {
        self.applied = applied;
        self.working = true;
    }

    pub(super) fn failed(&mut self) {
        self.applied = None;
        self.working = false;
    }
}

/// Resolve and activate the saved ADM playout endpoint when the ADM owns
/// playout. A software sink already playing on that device must not be
/// disturbed, so a session that owns the mixer passes `adm_owns_playout=false`
/// and keeps the saved id untouched.
pub(super) fn activate_saved_output(
    audio: &PlatformAudio,
    controls: &mut Controls,
    adm_owns_playout: bool,
    events: &Events,
) -> Option<u16> {
    if !adm_owns_playout {
        return None;
    }
    let id = controls.output.clone().filter(|id| !id.is_empty())?;
    match audio
        .resolve(&id, false)
        .filter(|index| audio.activate(*index, false))
    {
        Some(index) => {
            // Migrate an old `index:name` to the endpoint id the ADM actually
            // opened, so a later enumeration cannot select another device.
            controls.output = audio.device_id(index, false).or(Some(id));
            // Report the canonical endpoint immediately so the panel does not
            // wait for the next switch to learn what ADM is playing.
            events.push(Event::Output {
                applied: controls.output.clone(),
                audible: true,
                working: true,
                error: None,
            });
            Some(index)
        }
        None => {
            let message = "Выбранное устройство воспроизведения недоступно, используется системное; выберите устройство повторно.";
            controls.output = None;
            events.push(Event::DeviceError { message });
            events.push(Event::Output {
                applied: None,
                audible: true,
                working: true,
                error: Some(message),
            });
            None
        }
    }
}

/// Applied output id reported after an ADM switch. An explicit system-default
/// request stays `None` even though the ADM is pointed at the current default
/// GUID; only a non-empty saved endpoint is canonicalized to that GUID.
pub(super) fn output_applied_id(requested: &str, endpoint: Option<String>) -> Option<String> {
    if requested.is_empty() {
        None
    } else {
        endpoint.or_else(|| Some(requested.to_owned()))
    }
}

/// What the ADM path actually plays after a fallback/resume attempt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct AdmFallbackOutcome {
    /// Selected endpoint id only when that device was selected and started.
    /// `None` means the Windows default or no audible path.
    pub(super) applied: Option<String>,
    pub(super) started: bool,
}

/// Apply and start the ADM for a fallback or resume. The selected device is
/// tried first; if selecting or starting it fails, the Windows default is
/// selected and started instead and the outcome reports `applied: None` for
/// that default. A missing default resolution fails instead of guessing an
/// index.
pub(super) fn apply_adm_fallback(
    audio: &dyn platform::AdmPlayout,
    selected: Option<&str>,
    communications: bool,
) -> AdmFallbackOutcome {
    let (index, selected_id) = adm_fallback_output(
        selected,
        |id| audio.adm_resolve(id),
        |index| audio.adm_device_id(index),
    );
    if let Some(index) = index {
        if audio.adm_select(index) {
            let was_running = audio.adm_running();
            audio.adm_set_playout(true);
            // In `webrtc-sys` `AdmProxy`, `set_adm_playout_enabled(true)`
            // immediately starts `platform_adm_` inside `SwitchPlayoutMode()`
            // when `playing_ == true`; calling `adm_start()` again would hit
            // `InitPlayout()` on an already-playing core and fail.
            if (!was_running && audio.adm_running()) || audio.adm_start() {
                return AdmFallbackOutcome {
                    applied: selected_id,
                    started: true,
                };
            }
            if audio.adm_running() {
                let _ = audio.adm_stop();
            }
        }
    }
    let Some(default) = audio.adm_default(communications) else {
        audio.adm_set_playout(true);
        return AdmFallbackOutcome::default();
    };
    if !audio.adm_select(default) {
        audio.adm_set_playout(true);
        return AdmFallbackOutcome::default();
    }
    let was_running = audio.adm_running();
    audio.adm_set_playout(true);
    AdmFallbackOutcome {
        applied: None,
        started: (!was_running && audio.adm_running()) || audio.adm_start(),
    }
}

/// Pick the ADM target for a software-to-ADM fallback. The saved output is
/// applied when it still resolves; a missing or ambiguous selection falls back
/// to the Windows default and is reported as `None` so the UI does not keep
/// claiming the old device.
pub(super) fn adm_fallback_output(
    selected: Option<&str>,
    resolve: impl FnOnce(&str) -> Option<u16>,
    device_id: impl FnOnce(u16) -> Option<String>,
) -> (Option<u16>, Option<String>) {
    let Some(selected) = selected.filter(|id| !id.is_empty()) else {
        return (None, None);
    };
    let Some(index) = resolve(selected) else {
        return (None, None);
    };
    (
        Some(index),
        device_id(index).or_else(|| Some(selected.to_owned())),
    )
}

/// The platform ADM is stale when it is no longer initialized, when its
/// captured-sample duration stopped moving, or when it never reported any
/// capture after the transport connected.
pub(super) fn platform_input_stalled(
    running: bool,
    connected: bool,
    samples_seen: bool,
    since_progress: Duration,
    since_start: Duration,
) -> bool {
    if !running {
        return true;
    }
    if !connected {
        return false;
    }
    if samples_seen {
        since_progress >= Duration::from_secs(2)
    } else {
        since_start >= INPUT_CAPTURE_GRACE
    }
}

impl Session {
    fn migrate_default_endpoint(&mut self, input: bool, events: &Events) {
        let communications = input || self.viewer.is_none();
        let current = (self.default_endpoint)(input, communications);
        let Some(next_guid) = current.filter(|guid| !guid.is_empty()) else {
            return;
        };
        if input {
            if self.active_default_input_guid.as_deref() == Some(next_guid.as_str()) {
                return;
            }
            let switched = if self.mic.is_some() {
                self.install_software_input(None, events).is_ok()
            } else if self.sender.is_some() && self.adm_calls_allowed() {
                self.install_platform_input(None, events).is_ok()
            } else {
                false
            };
            if switched {
                self.active_default_input_guid = Some(next_guid);
            }
        } else {
            if self.active_default_output_guid.as_deref() == Some(next_guid.as_str()) {
                return;
            }
            if self.software_playout_mode() {
                let Some(playout) = &mut self.playout else {
                    return;
                };
                if playout.reopen_default().is_ok() {
                    self.active_default_output_guid = Some(next_guid);
                    self.playout_attempts.opened();
                    self.last_playout_report = std::time::Instant::now();
                    let mut stats = playout.stats();
                    stats.phase = PlayoutPhase::Unstable;
                    stats.reconnects = self.playout_reconnects;
                    stats.blocks_written = 0;
                    events.push(Event::Playout(self.path_report(stats)));
                    events.push(Event::Output {
                        applied: None,
                        audible: true,
                        working: true,
                        error: None,
                    });
                }
            } else if self.adm_calls_allowed() {
                let outcome = self.apply_adm_output(None);
                if outcome.started && outcome.applied.is_none() {
                    self.active_default_output_guid = Some(next_guid);
                }
                events.push(Event::Output {
                    applied: outcome.applied,
                    audible: outcome.started,
                    working: outcome.started,
                    error: None,
                });
            }
        }
    }

    /// A hot-unplugged device cannot be reported by WebRTC; poll the Core
    /// Audio list once a second (or immediately on `IMMNotificationClient`
    /// generation change) and fall back or migrate default endpoints.
    pub(super) fn check_devices(&mut self, events: &Events) {
        let gen_now = (self.default_endpoint_gen)();
        let gen_changed = gen_now != self.endpoint_gen;
        if !gen_changed && self.device_check.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.endpoint_gen = gen_now;
        self.device_check = std::time::Instant::now();
        for input in [true, false] {
            // A viewer session has no outgoing audio track. Its capture path
            // is intentionally closed and must never be recovered here.
            if input && self.sender.is_none() {
                continue;
            }
            let selected = if input {
                self.input_opened.as_deref()
            } else {
                self.output.applied.as_deref()
            };
            let Some(id) = selected.filter(|id| !id.is_empty()) else {
                self.migrate_default_endpoint(input, events);
                continue;
            };
            if input && self.mic.is_some() {
                // The software WinMM path is not enumerated by Core Audio: ask
                // the same resolver the capture path used, so an unplugged
                // selected microphone is recovered instead of staying silent.
                if crate::capture::input_available(id) {
                    continue;
                }
                self.recover_input(events);
                continue;
            }
            let resolved = if !input && self.software_playout_mode() {
                // The recovery ladder owns a missing sink; the ADM check would
                // look at a path this session disabled.
                if self.playout.is_none() {
                    continue;
                }
                // The room sink is a WinMM endpoint, not the ADM index.
                super::winmm_out::resolve_output(id).is_some()
            } else {
                self.audio.resolve(id, input).is_some()
            };
            if resolved {
                continue;
            }
            // The old index may now point at another device. Resolve the
            // system default from scratch instead of reusing it.
            let result = self.switch_device("", input, events);
            if !input {
                if result.switched || result.audible {
                    self.output.confirmed(result.applied.clone());
                } else {
                    self.output.failed();
                    self.output_index = None;
                }
                let message = if result.switched {
                    "Устройство воспроизведения отключено, используется системное."
                } else if result.audible {
                    "Устройство воспроизведения отключено, прежний путь восстановлен."
                } else {
                    "Устройство воспроизведения отключено, звук не восстановлен."
                };
                // The player needs the same result as a manual switch: the
                // fallback may have changed the actual endpoint while the
                // viewer still remembers the unplugged device.
                events.push(Event::Output {
                    applied: result.applied.clone(),
                    audible: result.audible,
                    working: result.switched || result.audible,
                    error: Some(message),
                });
            }
            if result.switched {
                if input {
                    self.controls.input = None;
                } else {
                    self.controls.output = None;
                    self.output.request(None);
                }
                if input {
                    events.push(Event::InputApplied {
                        generation: 0,
                        input: self.controls.input.clone(),
                        error: None,
                    });
                }
                events.push(Event::DeviceError {
                    message: if input {
                        "Микрофон отключён, используется системный."
                    } else {
                        "Устройство воспроизведения отключено, используется системное."
                    },
                });
            } else {
                events.push(Event::DeviceError {
                    message: if result.audible {
                        if input {
                            "Микрофон отключён, прежний путь восстановлен."
                        } else {
                            "Устройство воспроизведения отключено, прежний путь восстановлен."
                        }
                    } else if input {
                        "Микрофон отключён, звук не восстановлен."
                    } else {
                        "Устройство воспроизведения отключено, звук не восстановлен."
                    },
                });
            }
        }
        // Without an outgoing track there is no capture to watch or recover.
        if self.sender.is_none() {
            return;
        }
        let Some((failed, progress)) = self.mic.as_ref().map(|mic| (mic.failed(), mic.progress()))
        else {
            // The software block counter says nothing about the ADM path.
            // Initialization alone is not proof of recording either: the
            // platform source's captured-sample count must keep moving. Allow
            // a startup grace before the first stats report.
            if self.input_recovery_failed {
                return;
            }
            // Before the transport connects there is no capture stats signal
            // to judge; do not reopen the microphone just because the peer is
            // still negotiating.
            if self.peer.connection_state() != PeerConnectionState::Connected {
                return;
            }
            let stalled = platform_input_stalled(
                self.audio.running(true),
                // The stats probe runs after this check; let it establish the
                // connected baseline first.
                self.input_connected
                    && self.peer.connection_state() == PeerConnectionState::Connected,
                self.input_duration.is_some(),
                self.input_progress_at.elapsed(),
                self.input_started_at.elapsed(),
            );
            if stalled {
                self.recover_input(events);
            }
            return;
        };
        let now = std::time::Instant::now();
        if progress != self.input_progress {
            self.input_progress = progress;
            self.input_progress_at = now;
            match self.input_stable_since {
                Some(since) if now.duration_since(since) >= INPUT_STABLE_CAPTURE => {
                    // A single block was already proven not to be enough:
                    // clear the ladder only after sustained capture.
                    self.input_reopen_attempted = false;
                    self.input_recovery_failed = false;
                    self.input_system_attempts = 0;
                    self.input_stable_since = Some(now);
                }
                None => self.input_stable_since = Some(now),
                Some(_) => {}
            }
            return;
        }
        if failed || self.input_progress_at.elapsed() >= Duration::from_secs(2) {
            if !self.input_recovery_failed {
                self.recover_input(events);
            }
        }
    }
}
