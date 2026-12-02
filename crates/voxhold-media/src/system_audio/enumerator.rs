//! Render-session enumeration for the monitor capture plan.
//!
//! This slice only produces a snapshot: no mixer, engine or preflight consumes
//! it yet, so the module stays `pub(crate)`. The COM adapter in
//! [`mod@windows`] is a thin reader; [`snapshot`] is pure and tested without a
//! device.
//!
//! A capture must not keep using a snapshot forever. Windows reuses PIDs, so a
//! capture open re-enumerates the sessions and calls [`same_process`] for every
//! planned root. A PID whose creation time changed belongs to another process
//! and the capture must stop or re-plan.

use std::{
    collections::{BTreeMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
};

use super::{
    plan::{AudioSessionSnapshot, SessionRole, SessionState},
    process_tree::{ProcessTree, image_name},
};

/// One render session as the COM adapter reads it, before the process identity
/// and role are attached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RawSession {
    /// `IMMDevice::GetId` of the render endpoint.
    pub endpoint_id: String,
    /// Stable local hash of `GetSessionInstanceIdentifier`.
    pub instance_id: u64,
    pub pid: u32,
    pub state: SessionState,
    pub is_system_sounds: bool,
    /// Redacted image basename read independently from the process snapshot
    /// with `process_name(pid)`. `None` falls back to the tree image name.
    pub image_name: Option<String>,
}

/// Verified origin mapping. It is empty until a later slice proves a concrete
/// mixer relation, so every other session stays [`SessionRole::Unknown`].
/// A process name or an image path is never used as a guess.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RoleMap {
    roles: BTreeMap<u64, SessionRole>,
}

impl RoleMap {
    pub(crate) fn insert(&mut self, instance_id: u64, role: SessionRole) {
        self.roles.insert(instance_id, role);
    }

    pub(crate) fn role(&self, instance_id: u64) -> SessionRole {
        self.roles
            .get(&instance_id)
            .copied()
            .unwrap_or(SessionRole::Unknown)
    }
}

/// Turn the opaque Windows session instance identifier into a local id. This
/// is a local hash, not a network identifier and not a cryptographic value.
pub(crate) fn stable_instance_id(raw: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    raw.hash(&mut hasher);
    hasher.finish()
}

/// Attach the process identity and image name to one raw session.
pub(crate) fn snapshot(
    raw: &RawSession,
    tree: &ProcessTree,
    roles: &RoleMap,
) -> AudioSessionSnapshot {
    let node = tree.node(raw.pid);
    AudioSessionSnapshot {
        endpoint_id: raw.endpoint_id.clone(),
        instance_id: raw.instance_id,
        pid: raw.pid,
        creation_time: node.and_then(|node| node.creation_time),
        state: raw.state,
        is_system_sounds: raw.is_system_sounds,
        image_name: raw
            .image_name
            .as_deref()
            .map(image_name)
            .map(str::to_owned)
            .or_else(|| node.and_then(|node| node.image_name.clone())),
        role: roles.role(raw.instance_id),
    }
}

/// One snapshot of the process relation and all active render sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CaptureSnapshot {
    pub tree: ProcessTree,
    pub sessions: Vec<AudioSessionSnapshot>,
}

/// Windows source of [`CaptureSnapshot`]. The engine and preflight can
/// substitute a fake in tests without opening a device.
pub(crate) trait SessionSource {
    fn capture_snapshot(&self) -> Result<CaptureSnapshot, String>;
}

/// Whether the same process identity still exists in a newer snapshot. Call it
/// at capture open and before a long-running capture keeps a root; a PID alone
/// is not enough because Windows can reuse the number.
pub(crate) fn same_process(session: &AudioSessionSnapshot, tree: &ProcessTree) -> bool {
    match (session.creation_time, tree.node(session.pid)) {
        (Some(created), Some(node)) => node.creation_time == Some(created),
        _ => false,
    }
}

#[cfg(windows)]
mod windows;

// No consumer in this slice; the re-export keeps the adapter name stable for
// the engine/preflight PR.
#[cfg(windows)]
#[allow(unused_imports)]
pub(crate) use windows::SystemSessionSource;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_audio::{
        plan::SessionRole,
        process_tree::{ProcessNode, ProcessTree},
    };

    fn tree() -> ProcessTree {
        ProcessTree::new([
            ProcessNode {
                pid: 100,
                parent: 0,
                image_name: Some("game.exe".into()),
                creation_time: Some(42),
            },
            ProcessNode {
                pid: 200,
                parent: 0,
                image_name: Some("music.exe".into()),
                creation_time: Some(43),
            },
        ])
    }

    fn raw(pid: u32, instance_id: u64) -> RawSession {
        RawSession {
            endpoint_id: "endpoint".into(),
            instance_id,
            pid,
            state: SessionState::Active,
            is_system_sounds: false,
            image_name: None,
        }
    }

    #[test]
    fn a_raw_session_gets_the_endpoint_identity_and_an_unknown_role() {
        let snapshot = snapshot(&raw(100, 7), &tree(), &RoleMap::default());
        assert_eq!(snapshot.endpoint_id, "endpoint");
        assert_eq!(snapshot.instance_id, 7);
        assert_eq!(snapshot.pid, 100);
        assert_eq!(snapshot.creation_time, Some(42));
        assert_eq!(snapshot.image_name.as_deref(), Some("game.exe"));
        assert_eq!(snapshot.role, SessionRole::Unknown);
    }

    #[test]
    fn an_independent_session_image_is_redacted_and_preferred_over_the_tree() {
        let mut session = raw(100, 7);
        session.image_name = Some("C:\\Users\\alice\\actual.exe".into());
        let snapshot = snapshot(&session, &tree(), &RoleMap::default());
        assert_eq!(snapshot.image_name.as_deref(), Some("actual.exe"));
    }

    #[test]
    fn a_missing_session_image_falls_back_to_the_tree_image() {
        let snapshot = snapshot(&raw(100, 7), &tree(), &RoleMap::default());
        assert_eq!(snapshot.image_name.as_deref(), Some("game.exe"));
    }

    #[test]
    fn a_verified_mapping_overrides_only_its_session() {
        let mut roles = RoleMap::default();
        roles.insert(7, SessionRole::Reoutput);
        let mapped = snapshot(&raw(100, 7), &tree(), &roles);
        let other = snapshot(&raw(100, 8), &tree(), &roles);
        assert_eq!(mapped.role, SessionRole::Reoutput);
        assert_eq!(other.role, SessionRole::Unknown);
    }

    #[test]
    fn a_session_whose_process_is_not_in_the_snapshot_has_no_identity() {
        let snapshot = snapshot(&raw(999, 7), &tree(), &RoleMap::default());
        assert_eq!(snapshot.creation_time, None);
        assert_eq!(snapshot.image_name, None);
    }

    #[test]
    fn the_instance_hash_is_stable_and_distinguishes_sessions() {
        assert_eq!(
            stable_instance_id("session-a"),
            stable_instance_id("session-a")
        );
        assert_ne!(
            stable_instance_id("session-a"),
            stable_instance_id("session-b")
        );
    }

    #[test]
    fn revalidation_requires_the_same_creation_time() {
        let snapshot = snapshot(&raw(100, 7), &tree(), &RoleMap::default());
        assert!(same_process(&snapshot, &tree()));

        let original = tree();
        let nodes = original.pids().map(|pid| {
            let mut node = original.node(pid).expect("node").clone();
            if pid == 100 {
                node.creation_time = Some(99);
            }
            node
        });
        let reused = ProcessTree::new(nodes);
        assert!(!same_process(&snapshot, &reused));
    }

    #[test]
    fn a_session_without_a_creation_time_is_never_revalidated() {
        let mut snapshot = snapshot(&raw(100, 7), &tree(), &RoleMap::default());
        snapshot.creation_time = None;
        assert!(!same_process(&snapshot, &tree()));
    }
}
