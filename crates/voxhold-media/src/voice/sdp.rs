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
        for ufrag in sdp
            .lines()
            .filter_map(|line| line.strip_prefix("a=ice-ufrag:"))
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
            .or_else(|| candidate_ufrag(&self.candidate))
    }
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
