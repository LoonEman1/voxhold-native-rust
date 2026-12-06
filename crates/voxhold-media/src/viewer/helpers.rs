use serde_json::Value;

use super::Publication;

/// Every field that identifies a publication. `viewer_count` and timestamps
/// may change, but these four must match exactly.
pub fn same_identity(left: &Publication, right: &Publication) -> bool {
    left.server_id == right.server_id
        && left.channel_id == right.channel_id
        && left.publisher_user_id == right.publisher_user_id
        && left.publisher_connection_id == right.publisher_connection_id
}

pub(super) fn explicit_watch_tag<'a>(request_id: &'a str, data: &'a Value) -> Option<&'a str> {
    let field = |k| {
        data.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    field("watch_id")
        .or_else(|| field("request_id"))
        .or_else(|| (!request_id.is_empty()).then_some(request_id))
}

pub(super) fn watch_tags_match(request_id: &str, data: &Value, watch_request: &str) -> bool {
    let field = |k| data.get(k).and_then(Value::as_str);
    [
        field("watch_id"),
        field("request_id"),
        (!request_id.is_empty()).then_some(request_id),
    ]
    .into_iter()
    .flatten()
    .filter(|value| !value.is_empty())
    .all(|tag| tag == watch_request)
}

pub(super) fn sdp_ufrags(sdp: &str) -> Vec<String> {
    let mut ufrags = Vec::new();
    for line in sdp.replace("\r\n", "\n").lines() {
        if let Some(ufrag) = line.strip_prefix("a=ice-ufrag:")
            && !ufrags.iter().any(|value| value == ufrag)
        {
            ufrags.push(ufrag.to_owned());
        }
    }
    ufrags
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

pub fn request_number(request_id: &str) -> Option<u64> {
    request_id.strip_prefix("native-stream-")?.parse().ok()
}

pub fn final_close(reason: &str) -> bool {
    let r = reason.to_lowercase();
    ["permission", "access", "stopped", "replaced", "e2ee"]
        .iter()
        .any(|n| r.contains(n))
}
