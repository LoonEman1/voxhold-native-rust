//! ICE ufrag tracking, pending candidate buffering, and ICE-restart recovery grace.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use libwebrtc::{ice_candidate::IceCandidate, peer_connection::PeerConnection};

use crate::Candidate;

/// Bounded pending ICE while no matching remote description exists (server contract).
pub(super) const ICE_CAPACITY: usize = 64;
const COMPLETED_UFRAG_CAPACITY: usize = 16;
/// Grace aligned with backend v2.7.3's 3 s `restartICE` cycle so an ICE restart
/// started near `DISCONNECT_TIMEOUT` is not aborted before recovery completes.
pub(super) const ICE_RESTART_GRACE: Duration = Duration::from_secs(3);

/// ICE username fragments carried by the current remote SDP.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RemoteSdp {
    pub(super) ufrags: Vec<String>,
}

impl RemoteSdp {
    pub(super) fn new(sdp: &str) -> Self {
        let mut ufrags = Vec::new();
        for ufrag in sdp
            .lines()
            .filter_map(|line| line.trim().strip_prefix("a=ice-ufrag:"))
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if !ufrags.iter().any(|value| value == ufrag) {
                ufrags.push(ufrag.to_owned());
            }
        }
        Self { ufrags }
    }

    pub(super) fn accepts(&self, candidate: &Candidate) -> bool {
        candidate_ufrag_of(candidate).is_none_or(|ufrag| {
            self.ufrags.is_empty() || self.ufrags.iter().any(|value| value == ufrag)
        })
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

pub(super) fn candidate_ufrag_of(candidate: &Candidate) -> Option<&str> {
    candidate
        .username_fragment
        .as_deref()
        .filter(|value| !value.is_empty())
        .or_else(|| candidate_ufrag(&candidate.candidate))
}

/// Tracks active/retired remote ICE ufrags, queued pre-offer candidates, and
/// the recovery grace window across ICE restarts.
#[derive(Default)]
pub(super) struct IceState {
    remote_sdp: Option<RemoteSdp>,
    completed_ufrags: Vec<String>,
    pending_ice: VecDeque<Candidate>,
    restart_grace_until: Option<Instant>,
}

impl IceState {
    pub(super) fn is_old_candidate(&self, candidate: &Candidate) -> bool {
        candidate_ufrag_of(candidate).is_some_and(|ufrag| {
            self.completed_ufrags
                .iter()
                .any(|old| old.as_str() == ufrag)
        })
    }

    /// Record a new remote SDP, retire replaced ufrags, arm ICE-restart grace
    /// if the ufrags changed, and drain any buffered candidates that match.
    pub(super) fn accept_remote_sdp(&mut self, sdp: &str, now: Instant) -> Vec<Candidate> {
        let remote = RemoteSdp::new(sdp);
        let restarted = self
            .remote_sdp
            .as_ref()
            .is_some_and(|old| !old.ufrags.is_empty() && old.ufrags != remote.ufrags);
        if restarted {
            self.restart_grace_until = Some(now + ICE_RESTART_GRACE);
        }
        if let Some(old) = self.remote_sdp.replace(remote) {
            for ufrag in old.ufrags {
                let current = self
                    .remote_sdp
                    .as_ref()
                    .is_some_and(|cur| cur.ufrags.iter().any(|value| value == &ufrag));
                if !current && !self.completed_ufrags.iter().any(|value| value == &ufrag) {
                    self.completed_ufrags.push(ufrag);
                }
            }
            if self.completed_ufrags.len() > COMPLETED_UFRAG_CAPACITY {
                let excess = self.completed_ufrags.len() - COMPLETED_UFRAG_CAPACITY;
                self.completed_ufrags.drain(..excess);
            }
        }
        let mut ready = Vec::new();
        for _ in 0..self.pending_ice.len() {
            let Some(candidate) = self.pending_ice.pop_front() else {
                break;
            };
            if self
                .remote_sdp
                .as_ref()
                .is_some_and(|cur| cur.accepts(&candidate))
            {
                ready.push(candidate);
            } else if !self.is_old_candidate(&candidate) {
                self.pending_ice.push_back(candidate);
            }
        }
        ready
    }

    /// Filter stale candidates, apply candidates matching the current remote
    /// SDP immediately, or buffer early candidates until a matching offer lands.
    pub(super) async fn handle_candidate(&mut self, peer: &PeerConnection, candidate: Candidate) {
        if let Some(candidate) = self.classify_incoming(candidate) {
            add_ice(peer, candidate).await;
        }
    }

    fn classify_incoming(&mut self, candidate: Candidate) -> Option<Candidate> {
        if self.is_old_candidate(&candidate) {
            return None;
        }
        if self
            .remote_sdp
            .as_ref()
            .is_some_and(|remote| remote.accepts(&candidate))
        {
            return Some(candidate);
        }
        if self.pending_ice.len() >= ICE_CAPACITY {
            self.pending_ice.pop_front();
        }
        self.pending_ice.push_back(candidate);
        None
    }

    pub(super) fn disconnect_timed_out(
        &self,
        since: Instant,
        timeout: Duration,
        now: Instant,
    ) -> bool {
        now.duration_since(since) >= timeout
            && self.restart_grace_until.is_none_or(|until| now >= until)
    }

    pub(super) fn clear_restart_grace(&mut self) {
        self.restart_grace_until = None;
    }
}

pub(super) async fn add_ice(peer: &PeerConnection, candidate: Candidate) {
    let mid = candidate.sdp_mid.as_deref().unwrap_or_default();
    let index = candidate.sdp_mline_index.map(i32::from).unwrap_or(-1);
    if let Ok(parsed) = IceCandidate::parse(mid, index, &candidate.candidate) {
        let _ = peer.add_ice_candidate(parsed).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdp_with_ufrag(ufrag: &str) -> String {
        format!("v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=ice-ufrag:{ufrag}\r\n")
    }

    fn cand(id: u32, ufrag: Option<&str>) -> Candidate {
        Candidate {
            candidate: match ufrag {
                Some(u) => {
                    format!("candidate:{id} 1 udp 2130706431 192.0.2.1 5000 typ host ufrag {u}")
                }
                None => format!("candidate:{id} 1 udp 2130706431 192.0.2.1 5000 typ host"),
            },
            sdp_mid: Some("0".into()),
            sdp_mline_index: Some(0),
            username_fragment: ufrag.map(str::to_owned),
        }
    }

    #[test]
    fn queues_early_candidates_and_filters_completed_ufrags() {
        let mut ice = IceState::default();
        let t0 = Instant::now();
        // Early candidate before offer is buffered.
        assert!(ice.classify_incoming(cand(1, Some("u1"))).is_none());
        // Candidate for a future restart ufrag is also buffered after offer u1.
        let drained = ice.accept_remote_sdp(&sdp_with_ufrag("u1"), t0);
        assert_eq!(drained.len(), 1);
        assert!(ice.classify_incoming(cand(2, Some("u1"))).is_some());
        assert!(ice.classify_incoming(cand(3, Some("u2"))).is_none());

        // ICE restart replaces u1 -> u2: u2 drains, u1 becomes stale and is dropped.
        let drained = ice.accept_remote_sdp(&sdp_with_ufrag("u2"), t0 + Duration::from_secs(1));
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].username_fragment.as_deref(), Some("u2"));
        assert!(ice.is_old_candidate(&cand(4, Some("u1"))));
        assert!(ice.classify_incoming(cand(4, Some("u1"))).is_none());
    }

    #[test]
    fn ice_restart_grants_three_second_recovery_grace() {
        let mut ice = IceState::default();
        let t0 = Instant::now();
        ice.accept_remote_sdp(&sdp_with_ufrag("u1"), t0);
        let disconnected_at = t0 + Duration::from_secs(1);
        // Restart offer arrives 7s after disconnect (1s before 8s DISCONNECT_TIMEOUT).
        let restart_at = disconnected_at + Duration::from_secs(7);
        ice.accept_remote_sdp(&sdp_with_ufrag("u2"), restart_at);

        assert!(!ice.disconnect_timed_out(
            disconnected_at,
            Duration::from_secs(8),
            restart_at + Duration::from_secs(2),
        ));
        assert!(ice.disconnect_timed_out(
            disconnected_at,
            Duration::from_secs(8),
            restart_at + Duration::from_secs(3),
        ));
    }
}
