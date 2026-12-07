//! Render-session enumeration for the monitor capture plan.
//!
//! The publication wiring resolves the plan from this snapshot and reuses the
//! same root identities when the factory opens each process-loopback capture.
//! The COM adapter in [`mod@windows`] is a thin reader; [`snapshot`] is pure and
//! tested without a device.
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

/// Verified re-output executable basenames. This is a small, documented known
/// list for FxSound, the Voicemeeter family, virtual cables/routers and Windows
/// audio-routing hosts (`audiodg`/`svchost` used by "Listen to this device"),
/// not a universal virtual-mixer detector. A readable image that is not in this
/// list is still classified as [`SessionRole::Original`]; only an unreadable
/// image is [`SessionRole::Unknown`] and makes the plan unconfirmed.
const KNOWN_REOUTPUT_IMAGES: &[&str] = &[
    "fxsound",
    "fxsoundservice",
    "dfx",
    "dfxsharedapp64",
    "dfxsharedapp32",
    "voicemeeter",
    "voicemeeterx64",
    "voicemeeter8",
    "voicemeeter8x64",
    "voicemeeter_x64",
    "voicemeeterpro",
    "voicemeeterprox64",
    "voicemeeterpro_x64",
    "steelseriessonar",
    "steelseriessonarsvc",
    "sonar",
    "steelseriesgg",
    "steelseriesggclient",
    "wavelink",
    "wavelinkse",
    "vbmatrix",
    "vbmatrixx64",
    "vbmatrix_x64",
    "vbanreceptor",
    "vbantalkie",
    "vban2talkie",
    "audiorepeater",
    "audiorepeater_ks",
    "audiorepeater_mme",
    "audiorepeater_wdm",
    "vac",
    "audiorouter",
    "audiodg",
    "svchost",
    "obs64",
    "obs32",
    "rzthxhelper",
    "razerappengine",
    "nahimicservice",
    "nahimic3",
    "nahimicsvc64",
    "nahimicsvc32",
    "sonicstudio3",
    "ss3svc64",
    "ss3svc32",
];

/// Normalize an executable path or basename for the known list: only the last
/// path component, ASCII case-insensitive, without a trailing `.exe`.
pub(crate) fn normalized_image_basename(name: &str) -> String {
    let basename = image_name(name).to_ascii_lowercase();
    basename
        .strip_suffix(".exe")
        .unwrap_or(&basename)
        .to_owned()
}

/// Whether the readable image basename is one of the verified re-output
/// executables in [`KNOWN_REOUTPUT_IMAGES`] or known VB-Audio mixer prefixes.
pub(crate) fn is_known_reoutput_image(name: &str) -> bool {
    let normalized = normalized_image_basename(name);
    KNOWN_REOUTPUT_IMAGES.contains(&normalized.as_str())
        || normalized.starts_with("voicemeeter")
        || normalized.starts_with("vbmatrix")
        || normalized.starts_with("audiorepeater")
}

/// Verified origin mapping. Known re-output images are marked explicitly and
/// every other readable image is an original; an unreadable image has no entry
/// and stays [`SessionRole::Unknown`]. The planner never guesses from a process
/// name that was not readable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RoleMap {
    roles: BTreeMap<u64, SessionRole>,
}

impl RoleMap {
    pub(crate) fn insert(&mut self, instance_id: u64, role: SessionRole) {
        self.roles.insert(instance_id, role);
    }

    /// Build the role map from readable session images. A known re-output
    /// executable is [`SessionRole::Reoutput`]; every other readable image is
    /// [`SessionRole::Original`]. A session with neither a session image nor a
    /// process-tree image is left without an entry, so the plan reports
    /// [`SessionRole::Unknown`](super::plan::SessionRole::Unknown) and refuses to
    /// publish it as a confirmed route.
    pub(crate) fn from_raw_sessions(sessions: &[RawSession], tree: &ProcessTree) -> Self {
        let mut roles = Self::default();
        for session in sessions {
            let image = session
                .image_name
                .as_deref()
                .map(image_name)
                .filter(|name| !name.is_empty())
                .or_else(|| tree.image_name(session.pid));
            let Some(image) = image else {
                continue;
            };
            let role = if is_known_reoutput_image(image) {
                SessionRole::Reoutput
            } else {
                SessionRole::Original
            };
            roles.insert(session.instance_id, role);
        }
        roles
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
            .filter(|name| !name.is_empty())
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

/// Redacted image file name of this process. It identifies Voxhold in the plan
/// without exposing the installation path.
pub(crate) fn local_image_name() -> Option<String> {
    std::env::current_exe()
        .ok()?
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// A fresh process table for factory identity checks. It deliberately does not
/// reuse the snapshot that produced the plan, so PID reuse between planning and
/// each capture open is detected.
#[cfg(windows)]
pub(crate) fn fresh_process_tree() -> Result<ProcessTree, String> {
    windows::process_snapshot()
}

#[cfg(windows)]
mod windows;

// The re-export is the production source used by `wire`.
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
    fn known_mixer_images_are_reoutput_and_other_readable_images_are_original() {
        let mut fxsound = raw(100, 7);
        fxsound.image_name = Some("C:\\Program Files\\FxSound\\FxSound.exe".into());
        let mut voicemeeter = raw(200, 8);
        voicemeeter.image_name = Some("Voicemeeter_x64.exe".into());
        let mut game = raw(300, 9);
        game.image_name = Some("C:\\Games\\game.exe".into());

        let tree = ProcessTree::new([
            ProcessNode {
                pid: 100,
                parent: 0,
                image_name: Some("fxsound.exe".into()),
                creation_time: Some(1),
            },
            ProcessNode {
                pid: 200,
                parent: 0,
                image_name: Some("voicemeeter_x64.exe".into()),
                creation_time: Some(2),
            },
            ProcessNode {
                pid: 300,
                parent: 0,
                image_name: Some("game.exe".into()),
                creation_time: Some(3),
            },
        ]);
        let roles = RoleMap::from_raw_sessions(&[fxsound, voicemeeter, game], &tree);
        assert_eq!(roles.role(7), SessionRole::Reoutput);
        assert_eq!(roles.role(8), SessionRole::Reoutput);
        assert_eq!(roles.role(9), SessionRole::Original);
    }

    #[test]
    fn a_missing_image_stays_unknown_instead_of_becoming_an_original() {
        let mut unreadable = raw(100, 7);
        unreadable.image_name = None;
        let tree = ProcessTree::new([ProcessNode {
            pid: 100,
            parent: 0,
            image_name: None,
            creation_time: Some(42),
        }]);
        let roles = RoleMap::from_raw_sessions(&[unreadable], &tree);
        assert_eq!(roles.role(7), SessionRole::Unknown);
    }

    #[test]
    fn the_known_reoutput_list_is_normalized_and_case_insensitive() {
        for image in [
            "FxSound.exe",
            "C:\\Program Files\\Voicemeeter\\voicemeeter.exe",
            "voicemeeterx64.exe",
            "voicemeeterprox64.exe",
            "VOICEMEETER8X64.EXE",
            "VOICEMEETER8.EXE",
            "voicemeeter_x64.exe",
            "voicemeeterpro.exe",
            "voicemeeterpro_x64.exe",
            "vbmatrixx64.exe",
            "vbmatrix_x64.exe",
            "SteelSeriesSonar.exe",
            "WaveLink.exe",
            "audiorepeater_ks.exe",
            "audiorepeater_wdm.exe",
            "audiodg.exe",
            "svchost.exe",
            "dfx.exe",
            "obs64.exe",
        ] {
            assert!(is_known_reoutput_image(image), "{image}");
        }
        assert!(!is_known_reoutput_image("game.exe"));
        assert!(!is_known_reoutput_image("notvoicemeeterpro.exe"));
        assert_eq!(
            normalized_image_basename("C:\\Users\\alice\\FxSound.EXE"),
            "fxsound"
        );
    }

    #[test]
    fn listen_to_this_device_and_64bit_voicemeeter_sessions_are_marked_reoutput() {
        let mut audiodg = raw(410, 10);
        audiodg.image_name = Some("C:\\Windows\\System32\\audiodg.exe".into());
        audiodg.endpoint_id = "physical-headphones".into();
        let mut svchost = raw(411, 11);
        svchost.image_name = Some("svchost.exe".into());
        svchost.endpoint_id = "physical-headphones".into();
        let mut vm_x64 = raw(412, 12);
        vm_x64.image_name = Some("voicemeeterx64.exe".into());
        let mut vm_pro_x64 = raw(413, 13);
        vm_pro_x64.image_name = Some("voicemeeterprox64.exe".into());
        let mut game = raw(414, 14);
        game.image_name = Some("game.exe".into());
        let tree = ProcessTree::new([
            ProcessNode {
                pid: 410,
                parent: 0,
                image_name: Some("audiodg.exe".into()),
                creation_time: Some(10),
            },
            ProcessNode {
                pid: 411,
                parent: 0,
                image_name: Some("svchost.exe".into()),
                creation_time: Some(11),
            },
            ProcessNode {
                pid: 412,
                parent: 0,
                image_name: Some("voicemeeterx64.exe".into()),
                creation_time: Some(12),
            },
            ProcessNode {
                pid: 413,
                parent: 0,
                image_name: Some("voicemeeterprox64.exe".into()),
                creation_time: Some(13),
            },
            ProcessNode {
                pid: 414,
                parent: 0,
                image_name: Some("game.exe".into()),
                creation_time: Some(14),
            },
        ]);
        let raws = [audiodg, svchost, vm_x64, vm_pro_x64, game];
        let roles = RoleMap::from_raw_sessions(&raws, &tree);
        assert_eq!(roles.role(10), SessionRole::Reoutput);
        assert_eq!(roles.role(11), SessionRole::Reoutput);
        assert_eq!(roles.role(12), SessionRole::Reoutput);
        assert_eq!(roles.role(13), SessionRole::Reoutput);
        assert_eq!(roles.role(14), SessionRole::Original);

        let snapshots: Vec<_> = raws.iter().map(|r| snapshot(r, &tree, &roles)).collect();
        let plan = crate::system_audio::plan::plan_monitor_capture(
            &snapshots,
            &tree,
            414_000,
            Some("voxhold-native-rust.exe"),
        );
        assert_eq!(plan.roots, vec![414]);
        assert!(plan.excluded_roots.contains(&410));
        assert!(plan.excluded_roots.contains(&411));
        assert!(plan.excluded_roots.contains(&412));
        assert!(plan.excluded_roots.contains(&413));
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
