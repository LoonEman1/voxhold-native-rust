//! SDP helpers shared by the session: the ICE generations of the current
//! remote description and the ufrag of one candidate.

use libwebrtc::{
    ice_candidate::IceCandidate,
    peer_connection::AnswerOptions,
    session_description::{SdpType, SessionDescription},
};

use super::{COMPLETED_UFRAG_CAPACITY, Session};
use crate::{Candidate, Event, Events};

impl Session {
    pub(super) async fn answer(&mut self, sdp: &str, events: &Events) -> Result<(), &'static str> {
        let offer = SessionDescription::parse(sdp, SdpType::Offer)
            .map_err(|_| "Сервер прислал некорректное предложение WebRTC.")?;
        self.peer
            .set_remote_description(offer)
            .await
            .map_err(|_| "Не удалось применить предложение WebRTC.")?;
        let remote = RemoteSdp::new(sdp);
        if let Some(old) = self.remote_sdp.replace(remote) {
            for ufrag in old.ufrags {
                let current = self
                    .remote_sdp
                    .as_ref()
                    .is_some_and(|remote| remote.ufrags.iter().any(|value| value == &ufrag));
                if !current && !self.completed_ufrags.iter().any(|value| value == &ufrag) {
                    self.completed_ufrags.push(ufrag);
                }
            }
            if self.completed_ufrags.len() > COMPLETED_UFRAG_CAPACITY {
                let excess = self.completed_ufrags.len() - COMPLETED_UFRAG_CAPACITY;
                self.completed_ufrags.drain(..excess);
            }
        }
        let answer = self
            .peer
            .create_answer(AnswerOptions::default())
            .await
            .map_err(|_| "Не удалось создать ответ WebRTC.")?;
        let answer = if self.viewer.is_none() {
            let munged = enable_opus_fec_dtx(&answer.to_string());
            SessionDescription::parse(&munged, SdpType::Answer).unwrap_or(answer)
        } else {
            answer
        };
        let sdp = answer.to_string();
        self.peer
            .set_local_description(answer)
            .await
            .map_err(|_| "Не удалось применить локальный ответ WebRTC.")?;
        events.push(Event::Answer { sdp });
        self.update_bitrate();
        if self.viewer.is_none() {
            self.apply_audio_controls();
        }
        for _ in 0..self.pending_ice.len() {
            let Some(candidate) = self.pending_ice.pop_front() else {
                break;
            };
            if self
                .remote_sdp
                .as_ref()
                .is_some_and(|remote| remote.accepts(&candidate))
            {
                self.add_candidate(candidate).await;
            } else if !self.is_old_candidate(&candidate) {
                self.pending_ice.push_back(candidate);
            }
        }
        Ok(())
    }

    pub(super) fn is_old_candidate(&self, candidate: &Candidate) -> bool {
        candidate.ufrag().is_some_and(|ufrag| {
            self.completed_ufrags
                .iter()
                .any(|old| old.as_str() == ufrag)
        })
    }

    pub(super) async fn add_candidate(&self, candidate: Candidate) {
        let mid = candidate.sdp_mid.as_deref().unwrap_or_default();
        let index = candidate.sdp_mline_index.map(i32::from).unwrap_or(-1);
        if let Ok(parsed) = IceCandidate::parse(mid, index, &candidate.candidate) {
            let _ = self.peer.add_ice_candidate(parsed).await;
        }
    }
}

pub(super) struct RemoteSdp {
    pub(super) ufrags: Vec<String>,
}

impl RemoteSdp {
    pub(super) fn new(sdp: &str) -> Self {
        let mut ufrags = Vec::new();
        if sdp.trim().is_empty() {
            return Self { ufrags };
        }
        for ufrag in sdp
            .lines()
            .filter_map(|line| line.strip_prefix("a=ice-ufrag:"))
            .map(str::trim)
            .filter(|ufrag| !ufrag.is_empty())
        {
            if !ufrags.iter().any(|value| value == ufrag) {
                ufrags.push(ufrag.to_owned());
            }
        }
        Self { ufrags }
    }

    pub(super) fn accepts(&self, candidate: &Candidate) -> bool {
        candidate.ufrag().is_none_or(|ufrag| {
            self.ufrags.is_empty() || self.ufrags.iter().any(|value| value == ufrag)
        })
    }
}

impl Candidate {
    pub(super) fn ufrag(&self) -> Option<&str> {
        self.username_fragment
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| candidate_ufrag(&self.candidate))
    }
}

/// Ensure Opus `a=fmtp` in `m=audio` sections enables `useinbandfec=1` and `usedtx=1`.
pub(super) fn enable_opus_fec_dtx(sdp: &str) -> String {
    let line_ending = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing_newline = sdp.ends_with('\n');
    let lines: Vec<&str> = sdp.lines().collect();

    // First pass: collect Opus payload types inside `m=audio` sections.
    let mut opus_pts: Vec<String> = Vec::new();
    let mut fmtp_pts: Vec<String> = Vec::new();
    let mut in_audio = false;
    for &line in &lines {
        if line.starts_with("m=") {
            in_audio = line.starts_with("m=audio ");
            continue;
        }
        if !in_audio {
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            if let Some((pt, codec)) = rest.split_once(' ') {
                if codec.to_ascii_lowercase().starts_with("opus/48000")
                    && !opus_pts.iter().any(|existing| existing == pt)
                {
                    opus_pts.push(pt.to_owned());
                }
            }
        } else if let Some(rest) = line.strip_prefix("a=fmtp:") {
            if let Some((pt, _)) = rest.split_once(' ') {
                if !fmtp_pts.iter().any(|existing| existing == pt) {
                    fmtp_pts.push(pt.to_owned());
                }
            }
        }
    }
    if opus_pts.is_empty() {
        return sdp.to_owned();
    }

    let mut out = Vec::with_capacity(lines.len() + opus_pts.len());
    in_audio = false;
    for &line in &lines {
        if line.starts_with("m=") {
            in_audio = line.starts_with("m=audio ");
            out.push(line.to_owned());
            continue;
        }
        if in_audio {
            if let Some(rest) = line.strip_prefix("a=fmtp:") {
                if let Some((pt, params)) = rest.split_once(' ') {
                    if opus_pts.iter().any(|opus| opus == pt) {
                        let mut tokens: Vec<&str> = params
                            .split(';')
                            .map(str::trim)
                            .filter(|token| !token.is_empty())
                            .collect();
                        if !tokens.iter().any(|t| t.starts_with("useinbandfec=")) {
                            tokens.push("useinbandfec=1");
                        }
                        if !tokens.iter().any(|t| t.starts_with("usedtx=")) {
                            tokens.push("usedtx=1");
                        }
                        out.push(format!("a=fmtp:{pt} {}", tokens.join(";")));
                        continue;
                    }
                }
            }
            out.push(line.to_owned());
            if let Some(rest) = line.strip_prefix("a=rtpmap:") {
                if let Some((pt, _)) = rest.split_once(' ') {
                    if opus_pts.iter().any(|opus| opus == pt)
                        && !fmtp_pts.iter().any(|existing| existing == pt)
                    {
                        out.push(format!("a=fmtp:{pt} minptime=10;useinbandfec=1;usedtx=1"));
                    }
                }
            }
            continue;
        }
        out.push(line.to_owned());
    }

    let mut joined = out.join(line_ending);
    if trailing_newline {
        joined.push_str(line_ending);
    }
    joined
}

pub(super) fn candidate_ufrag(candidate: &str) -> Option<&str> {
    let mut tokens = candidate.split_ascii_whitespace().skip(8);
    while let (Some(key), Some(value)) = (tokens.next(), tokens.next()) {
        if key == "ufrag" {
            return Some(value);
        }
    }
    None
}
