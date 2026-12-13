//! Viewer ICE ufrag tracking, offer/candidate validation, and stale-generation filtering.

use std::time::Instant;

use serde_json::{Value, json};

use super::helpers::{
    candidate_ufrag, explicit_watch_tag, final_close, same_identity, sdp_ufrags, watch_tags_match,
};
use super::{Active, MAX_RETRIES, Outcome, RETIRED_UFRAG_CAPACITY, RETIRED_UFRAG_TTL, Viewer};
use crate::Candidate;
use crate::controller::Publication;

/// Extract the effective ICE username fragment of a candidate, ignoring empty or
/// whitespace-only `username_fragment` values and falling back to the `ufrag`
/// attribute inside the candidate SDP line.
pub(super) fn candidate_ufrag_of(candidate: &Candidate) -> Option<&str> {
    candidate
        .username_fragment
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| candidate_ufrag(&candidate.candidate))
}

impl Viewer {
    pub(super) fn on_watching(
        &mut self,
        request_id: &str,
        data: &Value,
        now: Instant,
    ) -> Vec<Outcome> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        if explicit_watch_tag(request_id, data) != Some(active.watch_request.as_str())
            || !watch_tags_match(request_id, data, &active.watch_request)
        {
            return Vec::new();
        }
        let Ok(publication) = serde_json::from_value::<Publication>(data["stream"].clone()) else {
            return self.fail("Некорректный ответ сервера", now);
        };
        if !same_identity(&publication, &active.publication) {
            return self.fail("Сервер выбрал другую трансляцию", now);
        }
        if let Some(active) = &mut self.active {
            active.publication = publication.clone();
            // The ACK does not attribute later untagged pushes. Leave
            // `received_signal` false until an offer/ICE/frame belongs to this
            // attempt, so the first ambiguous close after a switch stays
            // ignored.
        }
        if let Some(intent) = &mut self.intent {
            intent.publication = publication.clone();
        }
        let changed = self.catalog.upsert(publication);
        if changed {
            vec![Outcome::Catalog]
        } else {
            Vec::new()
        }
    }

    pub(super) fn on_closed(
        &mut self,
        request_id: &str,
        data: &Value,
        now: Instant,
    ) -> Vec<Outcome> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        // A tag that identifies the watch is authoritative. Publisher and
        // sender ids are not watch ids: a repeated P2P view of the same
        // publisher has the same `from_connection_id` but a new attempt.
        if let Some(tag) = explicit_watch_tag(request_id, data) {
            if tag != active.watch_request
                || !watch_tags_match(request_id, data, &active.watch_request)
            {
                return Vec::new();
            }
        } else if !active.received_signal
            && self.stale_close_available
            && self
                .stale_close_until
                .is_some_and(|deadline| now < deadline)
        {
            // The pinned backend does not tag pushed closes. One untagged close
            // immediately after a switch is ambiguous; keep the new attempt and
            // document that a strict attribution needs the backend watch id.
            self.stale_close_available = false;
            return Vec::new();
        }
        let reason = data["reason"].as_str().unwrap_or_default();
        if final_close(reason) || self.retries >= MAX_RETRIES {
            return self.fail("Трансляция завершена", now);
        }
        self.retries += 1;
        let selection = active.selection;
        let mut out = vec![
            Outcome::Status {
                selection,
                text: "Восстанавливаем трансляцию…".into(),
            },
            Outcome::Connected {
                selection,
                connected: false,
            },
        ];
        out.extend(self.restart(now));
        out
    }

    pub fn on_answer(&mut self, sdp: String) -> Vec<Outcome> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        let p2p = active.publication.mode == "p2p";
        let mut data = json!({"sdp":sdp});
        if p2p {
            data["target_connection_id"] = json!(active.publication.publisher_connection_id);
        }
        vec![Outcome::Send(self.signal(
            if p2p {
                "stream.p2p_answer"
            } else {
                "stream.webrtc_answer"
            },
            data,
        ))]
    }

    pub fn on_ice(&mut self, candidate: Candidate) -> Vec<Outcome> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        let p2p = active.publication.mode == "p2p";
        let mut data = json!({
            "candidate": candidate.candidate,
            "sdp_mid": candidate.sdp_mid,
            "sdp_mline_index": candidate.sdp_mline_index,
            "username_fragment": candidate.username_fragment
        });
        if p2p {
            data["target_connection_id"] = json!(active.publication.publisher_connection_id);
        }
        vec![Outcome::Send(self.untracked_signal(
            if p2p {
                "stream.p2p_ice_candidate"
            } else {
                "stream.ice_candidate"
            },
            data,
        ))]
    }

    pub(super) fn on_offer(
        &mut self,
        kind: &str,
        request_id: &str,
        data: &Value,
        now: Instant,
    ) -> Vec<Outcome> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        if explicit_watch_tag(request_id, data).is_some()
            && !watch_tags_match(request_id, data, &active.watch_request)
        {
            return Vec::new();
        }
        let p2p = kind == "stream.p2p_offer";
        let sender = data["from_connection_id"].as_str().unwrap_or_default();
        let mode = active.publication.mode.as_str();
        let accepted = if p2p {
            mode == "p2p" && sender == active.publication.publisher_connection_id
        } else {
            mode == "server"
        };
        let Some(sdp) = data["sdp"].as_str().filter(|sdp| !sdp.is_empty()) else {
            return Vec::new();
        };
        if !accepted {
            return Vec::new();
        }
        // Stale signaling is ignored before the codec is judged: an offer of
        // the publication this attempt replaced still names the old codec, so
        // reading it against the new catalogue would end a healthy view with a
        // false "server did not offer <new codec>" refusal.
        let ufrags = sdp_ufrags(sdp);
        if !ufrags.is_empty() && ufrags.iter().all(|ufrag| self.retired(now, ufrag)) {
            return Vec::new();
        }
        // The offer names the rendition profile. A stream this build cannot
        // decode is released with the ordinary `stream.leave` instead of
        // hanging on a black picture until the start deadline. The codec the
        // catalogue promised decides which payload really carries the stream;
        // audio m-lines belong to the separate voice path.
        if let Some(message) = self.offer_refusal(sdp, &active.publication) {
            return self.fail(&message, now);
        }
        let previous = self
            .active
            .as_mut()
            .map(|active| std::mem::take(&mut active.remote_ufrags))
            .unwrap_or_default();
        for ufrag in previous {
            if !ufrags.contains(&ufrag) {
                self.retire_ufrag(ufrag, now);
            }
        }
        if let Some(active) = &mut self.active {
            active.remote_ufrags = ufrags;
            active.received_signal = true;
            self.stale_close_until = None;
            self.stale_close_available = false;
        }
        vec![Outcome::Offer(sdp.to_owned())]
    }

    pub(super) fn on_ice_event(
        &mut self,
        kind: &str,
        request_id: &str,
        data: &Value,
        now: Instant,
    ) -> Vec<Outcome> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        if explicit_watch_tag(request_id, data).is_some()
            && !watch_tags_match(request_id, data, &active.watch_request)
        {
            return Vec::new();
        }
        let p2p = kind == "stream.p2p_ice_candidate";
        let sender = data["from_connection_id"].as_str().unwrap_or_default();
        let mode = active.publication.mode.as_str();
        let accepted = if p2p {
            mode == "p2p" && sender == active.publication.publisher_connection_id
        } else {
            mode == "server"
        };
        if !accepted {
            return Vec::new();
        }
        let candidate = Candidate {
            candidate: data["candidate"].as_str().unwrap_or_default().into(),
            sdp_mid: data["sdp_mid"].as_str().map(str::to_owned),
            sdp_mline_index: data["sdp_mline_index"]
                .as_u64()
                .and_then(|value| u16::try_from(value).ok()),
            username_fragment: data["username_fragment"]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
        };
        if let Some(ufrag) = candidate_ufrag_of(&candidate)
            && self.retired(now, ufrag)
        {
            return Vec::new();
        }
        // An unknown next generation is not stale: Pion may emit the first
        // ICE candidate after SetLocalDescription but before the restarted
        // offer reaches this client. The engine keeps it in its bounded
        // pending buffer until an offer with that ufrag is accepted.
        let Some(active) = &mut self.active else {
            return Vec::new();
        };
        active.received_signal = true;
        self.stale_close_until = None;
        self.stale_close_available = false;
        vec![Outcome::Ice(candidate)]
    }

    pub(super) fn retire(&mut self, active: &Active, now: Instant) {
        for ufrag in &active.remote_ufrags {
            self.retire_ufrag(ufrag.clone(), now);
        }
    }

    pub(super) fn retire_ufrag(&mut self, ufrag: String, now: Instant) {
        self.retired_ufrags.retain(|(value, _)| value != &ufrag);
        self.retired_ufrags.push_back((ufrag, now));
        while self.retired_ufrags.len() > RETIRED_UFRAG_CAPACITY {
            self.retired_ufrags.pop_front();
        }
    }

    pub(super) fn retired(&self, now: Instant, ufrag: &str) -> bool {
        self.retired_ufrags
            .iter()
            .any(|(value, at)| value == ufrag && now.duration_since(*at) < RETIRED_UFRAG_TTL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::Publication;
    use serde_json::json;

    #[test]
    fn empty_username_fragment_falls_back_to_candidate_ufrag_for_filtering_and_forwarding() {
        let now = Instant::now();
        let pub_a = Publication {
            server_id: 1,
            channel_id: 10,
            publisher_user_id: 1,
            publisher_connection_id: "a".into(),
            mode: "server".into(),
            codec: "vp8".into(),
            has_audio: false,
            viewer_count: 1,
            started_at_ms: 1,
        };
        let pub_b = Publication {
            publisher_connection_id: "b".into(),
            ..pub_a.clone()
        };
        let mut viewer = Viewer::new(1, 10);
        viewer.on_server_event(
            "stream.snapshot",
            "",
            &json!({"streams": [pub_a.clone(), pub_b.clone()]}),
            now,
        );
        viewer.set_joined(true, now);
        viewer.select(&pub_a, 1, now);
        viewer.on_server_event(
            "stream.webrtc_offer",
            "",
            &json!({"sdp": "v=0\r\na=ice-ufrag:old-ufrag\r\n"}),
            now,
        );

        // Switch to B and retire `old-ufrag`.
        let switch = viewer.select(&pub_b, 2, now);
        let leave_id = switch
            .iter()
            .find_map(|o| match o {
                Outcome::Send(sig) if sig.kind == "stream.leave" => sig.request_id.clone(),
                _ => None,
            })
            .unwrap();
        viewer.on_server_event("stream.left", &leave_id, &json!({}), now);

        // Server sends a stale candidate with `username_fragment: ""` (empty string)
        // whose candidate line carries `ufrag old-ufrag`: it MUST still be rejected
        // as retired instead of bypassing the filter with `Some("")`.
        let stale = viewer.on_server_event(
            "stream.ice_candidate",
            "",
            &json!({
                "candidate": "candidate:1 1 udp 1 127.0.0.1 9 typ host ufrag old-ufrag",
                "sdp_mid": "0",
                "sdp_mline_index": 0,
                "username_fragment": ""
            }),
            now,
        );
        assert!(
            stale.is_empty(),
            "empty username_fragment must fall back to candidate ufrag and reject retired candidate: {stale:?}"
        );

        // A valid candidate for B with `username_fragment: ""` must normalize to
        // `None` and compute its effective `ufrag()` from the candidate string.
        let valid = viewer.on_server_event(
            "stream.ice_candidate",
            "",
            &json!({
                "candidate": "candidate:2 1 udp 1 127.0.0.1 10 typ host ufrag new-ufrag",
                "sdp_mid": "0",
                "sdp_mline_index": 0,
                "username_fragment": "  "
            }),
            now,
        );
        assert_eq!(valid.len(), 1);
        match &valid[0] {
            Outcome::Ice(c) => {
                assert_eq!(c.username_fragment, None);
                assert_eq!(candidate_ufrag_of(c), Some("new-ufrag"));
            }
            other => panic!("expected Outcome::Ice, got {other:?}"),
        }
    }
}
