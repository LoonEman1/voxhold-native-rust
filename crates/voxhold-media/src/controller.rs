//! Headless voice-session state and signaling helpers. The application owns the
//! socket and drives this controller on its network task.
use crate::{Candidate, Command, Controls, Event};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Participant {
    pub connection_id: String,
    pub user_id: i64,
    pub server_id: i64,
    pub channel_id: i64,
    #[serde(default)]
    pub self_mute: bool,
    #[serde(default)]
    pub self_deaf: bool,
    #[serde(default)]
    pub server_mute: bool,
    #[serde(default)]
    pub reconnecting: bool,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Publication {
    pub server_id: i64,
    pub channel_id: i64,
    pub publisher_user_id: i64,
    pub publisher_connection_id: String,
    pub mode: String,
    pub codec: String,
    pub has_audio: bool,
    pub viewer_count: i64,
    pub started_at_ms: i64,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Signal {
    pub kind: &'static str,
    pub data: Value,
    pub request_id: Option<String>,
}
#[derive(Clone, Debug)]
pub enum Action {
    Send(Signal),
    Media(Command),
    Notice(&'static str),
    Reconnect,
    Closed(&'static str),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppliedAudio {
    /// `software` for the WinMM 48 kHz path or `platform` for ADM fallback.
    pub capture: &'static str,
    /// Effective noise mode. Platform fallback always reports `auto`.
    pub noise_mode: &'static str,
    pub echo_cancellation: bool,
    pub auto_gain_control: bool,
    /// The room is played by the software mixer, so the participant gain,
    /// limiter and post-mix meter are real.
    pub software_mixer: bool,
}

pub struct VoiceController {
    pub server_id: i64,
    pub channel_id: i64,
    pub resume_connection_id: Option<String>,
    pub participants: Vec<Participant>,
    pub local_mutes: HashSet<String>,
    pub speaking: HashMap<String, bool>,
    pub joined: bool,
    pub controls: Controls,
    pub self_muted: bool,
    pub server_muted: bool,
    /// Pre-gate local microphone level of the real capture track.
    pub local_level: f64,
    /// Once the software capture reports its pre-gate meter, the post-gate
    /// `MediaSource` level must not overwrite it with a different scale.
    input_level_seen: bool,
    /// Whole 10 ms blocks discarded by the bounded PCM queue or the source.
    pub input_dropped: u64,
    /// Aggregate software-capture counters carried by the same `InputLevel`
    /// event: playback gaps, blocks lost to the queue ceiling, skipped slots,
    /// short-late ticks and source send errors. Counters only, no PCM.
    pub input_underruns: u64,
    pub input_overflow_blocks: u64,
    pub input_late_ticks: u64,
    pub input_late_sends: u64,
    pub input_source_errors: u64,
    pub input_muted: bool,
    /// Last applied capture chain reported by the media engine.
    pub applied_audio: Option<AppliedAudio>,
    /// Last measured post-mix playout level and counters.
    pub playout: Option<crate::mixer::PlayoutStats>,
    owners: HashMap<String, String>,
    /// Last known mid for every receiver track. Renegotiation replaces the
    /// mid -> owner map; without this link an existing receiver whose
    /// `on_track` is not repeated would lose its owner and its gain.
    track_mids: HashMap<String, String>,
    tracks: HashMap<String, String>,
    join_seq: u64,
    join_request_id: Option<String>,
}
impl VoiceController {
    pub fn new(server_id: i64, channel_id: i64, controls: Controls, self_muted: bool) -> Self {
        Self {
            server_id,
            channel_id,
            resume_connection_id: None,
            participants: Vec::new(),
            local_mutes: HashSet::new(),
            speaking: HashMap::new(),
            joined: false,
            controls,
            self_muted,
            server_muted: false,
            local_level: 0.0,
            input_level_seen: false,
            input_dropped: 0,
            input_underruns: 0,
            input_overflow_blocks: 0,
            input_late_ticks: 0,
            input_late_sends: 0,
            input_source_errors: 0,
            input_muted: true,
            applied_audio: None,
            playout: None,
            owners: HashMap::new(),
            track_mids: HashMap::new(),
            tracks: HashMap::new(),
            join_seq: 0,
            join_request_id: None,
        }
    }

    pub fn reset_transport(&mut self) {
        self.joined = false;
        self.join_request_id = None;
        self.owners.clear();
        self.track_mids.clear();
        self.tracks.clear();
        self.speaking.clear();
        self.input_level_seen = false;
        self.applied_audio = None;
    }
    /// Speech for the current connection, separate from the pre-gate mic meter.
    pub(crate) fn local_speaking(&self) -> bool {
        self.joined
            && !self.controls.muted
            && !self.controls.deafened
            && !self.server_muted
            && (!self.input_level_seen || !self.input_muted)
            && self.local_level >= crate::voice::SPEAKING_THRESHOLD
    }

    fn signal(kind: &'static str, data: Value) -> Action {
        Action::Send(Signal {
            kind,
            data,
            request_id: None,
        })
    }
    /// The media state this session should run with, including server mute.
    pub fn effective(&self) -> Controls {
        let mut c = self.controls.clone();
        c.muted |= self.server_muted;
        c
    }
    pub fn update_controls(&mut self, mut controls: Controls, self_muted: bool) -> Vec<Action> {
        let state_changed =
            self_muted != self.self_muted || controls.deafened != self.controls.deafened;
        let track_controls_changed = controls.user_volumes != self.controls.user_volumes
            || controls.deafened != self.controls.deafened;
        let previous_sources: HashMap<String, (f64, bool)> =
            if track_controls_changed && self.joined {
                self.tracks
                    .iter()
                    .map(|(track, owner)| (track.clone(), self.source_for(owner)))
                    .collect()
            } else {
                HashMap::new()
            };
        // The input device is owned by the explicit `SelectInput` request. A
        // generic mute/DSP update that was queued before the user picked a
        // different device must not revert that choice.
        controls.input = self.controls.input.clone();
        self.controls = controls;
        self.self_muted = self_muted;
        // Capture stays closed until the server confirmed `voice.joined`; the
        // panel may update mute/deafen/PTT while the join is still pending.
        let mut a = if self.joined {
            vec![Action::Media(Command::State(self.effective()))]
        } else {
            Vec::new()
        };
        if track_controls_changed && self.joined {
            for (track, owner) in &self.tracks {
                let (gain, muted) = self.source_for(owner);
                if previous_sources.get(track) != Some(&(gain, muted)) {
                    a.push(Action::Media(Command::Volume {
                        track_id: track.clone(),
                        gain,
                        muted,
                    }));
                }
            }
        }
        if self.joined && state_changed {
            a.push(Self::signal(
                "voice.state_update",
                json!({"self_mute":self_muted,"self_deaf":self.controls.deafened}),
            ));
        }
        a
    }
    pub fn set_local_mute(&mut self, connection: &str, muted: bool) -> Vec<Action> {
        if muted {
            self.local_mutes.insert(connection.into());
        } else {
            self.local_mutes.remove(connection);
        }
        self.tracks
            .iter()
            .filter(|(_, owner)| owner.as_str() == connection)
            .map(|(track, owner)| {
                let (gain, muted) = self.source_for(owner);
                Action::Media(Command::Volume {
                    track_id: track.clone(),
                    gain,
                    muted,
                })
            })
            .collect()
    }

    /// Audible gain and the separate mute flag of one participant. The
    /// percentage is stored by the stable user id and resolved through the
    /// current roster entry for `owner`; a connection id that now belongs to
    /// somebody else never inherits the previous user's volume.
    fn source_for(&self, owner: &str) -> (f64, bool) {
        let muted = self.controls.deafened || self.local_mutes.contains(owner);
        (self.user_gain(owner), muted)
    }

    fn user_gain(&self, owner: &str) -> f64 {
        let user = self
            .participants
            .iter()
            .find(|participant| participant.connection_id == owner)
            .map(|participant| participant.user_id);
        let volume = user
            .and_then(|id| self.controls.user_volumes.get(&id).copied())
            .unwrap_or(100);
        (volume.clamp(0, 200) as f64) / 100.0
    }
    pub fn media_event(&mut self, event: Event) -> Vec<Action> {
        match event {
            Event::Answer { sdp } if self.joined => {
                vec![Self::signal("voice.webrtc_answer", json!({"sdp":sdp}))]
            }
            Event::Ice(c) if self.joined => vec![Self::signal(
                "voice.ice_candidate",
                json!({"candidate":c.candidate,"sdp_mid":c.sdp_mid,"sdp_mline_index":c.sdp_mline_index,"username_fragment":c.username_fragment}),
            )],
            Event::Track {
                track_id,
                mid: Some(mid),
                ..
            } => {
                let stale_tracks: Vec<String> = self
                    .track_mids
                    .iter()
                    .filter(|(existing_id, existing_mid)| {
                        existing_mid.as_str() == mid && existing_id.as_str() != track_id
                    })
                    .map(|(existing_id, _)| existing_id.clone())
                    .collect();
                let mut actions = Vec::new();
                for stale in stale_tracks {
                    self.track_mids.remove(&stale);
                    if self.tracks.remove(&stale).is_some() {
                        actions.push(Action::Media(Command::Volume {
                            track_id: stale,
                            gain: 0.0,
                            muted: true,
                        }));
                    }
                }
                self.track_mids.insert(track_id.clone(), mid.clone());
                if let Some(owner) = self.owners.get(&mid) {
                    self.tracks.insert(track_id.clone(), owner.clone());
                    let (gain, muted) = self.source_for(owner);
                    actions.push(Action::Media(Command::Volume {
                        track_id,
                        gain,
                        muted,
                    }));
                }
                actions
            }
            Event::Level {
                track_id: Some(id),
                level,
            } => {
                if let Some(owner) = self.tracks.get(&id) {
                    self.speaking.insert(owner.clone(), level >= 0.018);
                }
                vec![]
            }
            Event::Level {
                track_id: None,
                level,
            } => {
                // The post-gate `MediaSource` level is a fallback for the
                // platform path. The software path already reports its
                // pre-gate meter, and mixing the two scales makes the room
                // indicator jump to zero on every speech-to-silence edge.
                if !self.input_level_seen {
                    self.local_level = level;
                }
                vec![]
            }
            Event::InputLevel {
                level,
                muted,
                dropped,
                underruns,
                overflow_blocks,
                late_ticks,
                late_sends,
                source_errors,
            } => {
                // Pre-gate software meter: it must show a quiet background
                // while the gate transmits nothing.
                self.local_level = level;
                self.input_level_seen = true;
                self.input_muted = muted;
                self.input_dropped = dropped;
                self.input_underruns = underruns;
                self.input_overflow_blocks = overflow_blocks;
                self.input_late_ticks = late_ticks;
                self.input_late_sends = late_sends;
                self.input_source_errors = source_errors;
                vec![]
            }
            Event::Audio {
                capture,
                noise_mode,
                echo_cancellation,
                auto_gain_control,
                software_mixer,
            } => {
                if capture == "platform" {
                    // The platform path has no InputLevel; let MediaSource level
                    // drive the meter again instead of freezing the last
                    // software value.
                    self.input_level_seen = false;
                }
                self.applied_audio = Some(AppliedAudio {
                    capture,
                    noise_mode,
                    echo_cancellation,
                    auto_gain_control,
                    software_mixer,
                });
                vec![]
            }
            Event::Playout(stats) => {
                self.playout = Some(stats);
                vec![]
            }
            Event::State { state: "closed" } => vec![Action::Reconnect],
            Event::DeviceError { message } => vec![Action::Notice(message)],
            Event::Error { message } => {
                if message.contains("Превышено время")
                    || message.contains("заняло слишком много времени")
                {
                    vec![Action::Reconnect]
                } else {
                    vec![Action::Closed(message)]
                }
            }
            _ => vec![],
        }
    }
    /// Connections that currently own an audible remote track. The room only
    /// offers "mute locally" for these participants.
    pub fn connections_with_audio(&self) -> HashSet<String> {
        self.tracks.values().cloned().collect()
    }
    pub fn on_signal(&mut self, kind: &str, data: &Value) -> Vec<Action> {
        self.on_signal_with_id(kind, "", data)
    }

    pub fn on_signal_with_id(&mut self, kind: &str, request_id: &str, data: &Value) -> Vec<Action> {
        match kind {
            "ready" => {
                self.join_seq = self.join_seq.wrapping_add(1);
                let req_id = format!("native-voice-join-{}", self.join_seq);
                self.join_request_id = Some(req_id.clone());
                let mut d = json!({"server_id":self.server_id,"channel_id":self.channel_id,"self_mute":self.self_muted,"self_deaf":self.controls.deafened});
                if let Some(id) = &self.resume_connection_id {
                    d["resume_connection_id"] = json!(id);
                }
                vec![Action::Send(Signal {
                    kind: "voice.join",
                    data: d,
                    request_id: Some(req_id),
                })]
            }
            "voice.joined" => {
                let Ok(p) = serde_json::from_value::<Participant>(data["participant"].clone())
                else {
                    return vec![Action::Closed("Некорректный ответ сервера")];
                };
                if p.channel_id != self.channel_id {
                    return vec![Action::Closed("Некорректный ответ сервера")];
                }
                if data["e2ee_required"].as_bool().unwrap_or(false) {
                    return vec![Action::Closed(
                        "Для голосового канала требуется E2EE, которое пока недоступно",
                    )];
                }
                self.joined = true;
                self.join_request_id = None;
                self.input_level_seen = false;
                self.server_muted = p.server_mute;
                self.resume_connection_id = Some(p.connection_id);
                self.participants =
                    serde_json::from_value(data["participants"].clone()).unwrap_or_default();
                vec![
                    Action::Media(Command::State(self.effective())),
                    Self::signal(
                        "voice.state_update",
                        json!({"self_mute":self.self_muted,"self_deaf":self.controls.deafened}),
                    ),
                ]
            }
            "voice.webrtc_offer" if self.joined => {
                if let Some(sdp) = data["sdp"].as_str().filter(|s| !s.is_empty()) {
                    let owners = track_owners(sdp);
                    let known: Vec<_> = self
                        .track_mids
                        .iter()
                        .map(|(track, mid)| (track.clone(), mid.clone()))
                        .collect();
                    let mut removed_tracks = Vec::new();
                    for (track, mid) in known {
                        if let Some(owner) = owners.get(&mid) {
                            self.tracks.insert(track, owner.clone());
                        } else {
                            self.track_mids.remove(&track);
                            if self.tracks.remove(&track).is_some() {
                                removed_tracks.push(track);
                            }
                        }
                    }
                    self.owners = owners;
                    let mut actions = vec![Action::Media(Command::Offer { sdp: sdp.into() })];
                    // Silence removed/deactivated receivers right away so a
                    // draining NativeAudioStream cannot play at default gain.
                    for track in removed_tracks {
                        actions.push(Action::Media(Command::Volume {
                            track_id: track,
                            gain: 0.0,
                            muted: true,
                        }));
                    }
                    // Apply the configured gain again to receivers that
                    // survived the renegotiation without another on_track.
                    for (track, owner) in &self.tracks {
                        let (gain, muted) = self.source_for(owner);
                        actions.push(Action::Media(Command::Volume {
                            track_id: track.clone(),
                            gain,
                            muted,
                        }));
                    }
                    actions
                } else {
                    vec![Action::Closed("Некорректное предложение WebRTC")]
                }
            }
            "voice.webrtc_offer" => vec![Action::Closed("Предложение получено до входа в канал")],
            "voice.ice_candidate" if self.joined => vec![Action::Media(Command::Ice(Candidate {
                candidate: data["candidate"].as_str().unwrap_or_default().into(),
                sdp_mid: data["sdp_mid"].as_str().map(str::to_owned),
                sdp_mline_index: data["sdp_mline_index"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok()),
                username_fragment: data["username_fragment"].as_str().map(str::to_owned),
            }))],
            "voice.participant_joined" | "voice.state_updated" | "voice.participant_left" => {
                if let Ok(p) = serde_json::from_value::<Participant>(data.clone()) {
                    if p.channel_id == self.channel_id {
                        let mut out = Vec::new();
                        if kind == "voice.state_updated"
                            && self.resume_connection_id.as_deref() == Some(&p.connection_id)
                            && self.server_muted != p.server_mute
                        {
                            self.server_muted = p.server_mute;
                            out.push(Action::Media(Command::State(self.effective())));
                        }
                        self.participants
                            .retain(|old| old.connection_id != p.connection_id);
                        if kind == "voice.participant_left" {
                            self.local_mutes.remove(&p.connection_id);
                            self.speaking.remove(&p.connection_id);
                            let left_tracks: Vec<String> = self
                                .tracks
                                .iter()
                                .filter(|(_, owner)| owner.as_str() == p.connection_id)
                                .map(|(track, _)| track.clone())
                                .collect();
                            for track in left_tracks {
                                self.tracks.remove(&track);
                                self.track_mids.remove(&track);
                                out.push(Action::Media(Command::Volume {
                                    track_id: track,
                                    gain: 0.0,
                                    muted: true,
                                }));
                            }
                        } else {
                            self.participants.push(p);
                        }
                        return out;
                    }
                }
                vec![]
            }
            "voice.webrtc_closed" => {
                self.joined = false;
                match data["reason"].as_str().unwrap_or_default() {
                    "voice session moved to another connection"
                    | "voice channel encryption changed"
                    | "voice e2ee device was revoked"
                    | "voice permission was revoked"
                    | "channel access was revoked" => {
                        vec![Action::Closed("Голосовое соединение завершено сервером")]
                    }
                    _ => vec![Action::Reconnect],
                }
            }
            "voice.left" => {
                self.joined = false;
                vec![Action::Closed("Голосовое соединение завершено сервером")]
            }
            "error" => {
                let join_refused =
                    !request_id.is_empty() && self.join_request_id.as_deref() == Some(request_id);
                let auth_refused =
                    matches!(data["code"].as_str(), Some("unauthorized" | "forbidden"));
                if !self.joined || join_refused || auth_refused {
                    vec![Action::Closed("Сервер отклонил голосовое соединение")]
                } else {
                    vec![]
                }
            }
            _ => vec![],
        }
    }
}
/// Only unambiguous, active SFU audio labels are mapped to participants.
pub fn track_owners(sdp: &str) -> HashMap<String, String> {
    let mut owners = HashMap::new();
    let normalized = sdp.replace("\r\n", "\n");
    for section in normalized.split("\nm=") {
        let mut lines = section.trim_start_matches("m=").lines();
        let Some(first) = lines.next() else { continue };
        let fields: Vec<_> = first.split_whitespace().collect();
        if fields.len() < 2 || fields[0] != "audio" || fields[1] == "0" {
            continue;
        }
        let (mut mid, mut label, mut ambiguous, mut inactive) = ("", "", false, false);
        for line in lines.map(str::trim) {
            if line == "a=inactive" || line == "a=recvonly" {
                inactive = true;
            }
            if let Some(v) = line.strip_prefix("a=mid:") {
                mid = v;
            }
            if line.starts_with("a=msid:")
                || (line.starts_with("a=ssrc:") && line.contains(" msid:"))
            {
                let parts: Vec<_> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    if let Some(v) = parts.last().unwrap().strip_prefix("audio-") {
                        if !label.is_empty() && label != v {
                            ambiguous = true;
                        }
                        label = v;
                    }
                }
            }
        }
        if !inactive && !ambiguous && !mid.is_empty() && !label.is_empty() {
            owners.insert(mid.into(), label.into());
        }
    }
    owners
}
#[cfg(test)]
mod speech_tests;

#[cfg(test)]
mod tests;
