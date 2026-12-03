//! Pure capture plan for a monitor share.
//!
//! A virtual mixer (FxSound, Voicemeeter) may re-output an application stream
//! into another process. Capturing the whole default endpoint then carries the
//! same playback twice. The monitor scope instead captures the **original**
//! render sessions of the applications, one process-loopback client per
//! deduplicated process-tree root. This module only decides which roots are
//! safe to capture; it never opens a device, so every rule is testable without
//! Windows.
//!
//! Exact guarantee of this slice: a root is planned only when its whole known
//! subtree is free of Voxhold (local process, same image, or a Voxhold session)
//! and of a verified mixer re-output, and the root's own ancestry is known. A
//! subtree that contains either blocker is excluded. A subtree whose relation
//! to a blocker or to another wanted process cannot be decided is excluded or
//! reported as unconfirmed; it is never silently treated as a separate
//! application. A session with an unverified origin is kept but the plan is not
//! confirmed. A verified mixer re-output is never planned as an original.
//!
//! Rules:
//! - only active, non-system-sounds sessions are planned;
//! - every session on a PID that has any Voxhold-identified session is treated
//!   as Voxhold, so an app and a Voxhold helper never share a captured tree;
//! - any PID with a verified re-output session is excluded as a whole, even
//!   when it also has an Original session, and a root that contains it is
//!   excluded too;
//! - a wanted process joins the highest wanted ancestor whose subtree is
//!   Voxhold-free; if there is none, the process is a root only when its own
//!   subtree is Voxhold-free, otherwise it is excluded with a notice;
//! - unknown ancestry (missing parent, cycle, depth bound) is reported and the
//!   affected subtree is excluded rather than guessed;
//! - several active sessions of one process in a captured subtree are reported
//!   as a shared-process boundary: Windows process loopback cannot split tabs
//!   or windows inside one process;
//! - the result and every notice are sorted for deterministic capture.

use super::process_tree::{Ancestry, ProcessTree, image_name};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// State of one Windows audio session, as `IAudioSessionControl::GetState`
/// reports it. `Inactive` sessions are not playing; they are skipped until the
/// next plan sees them active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Active,
    Inactive,
    Expired,
}

/// Verified origin of one render session. The Windows adapter sets `Unknown`
/// for every session until a later slice proves a mapping; the planner never
/// guesses that a mixer process is an original application.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionRole {
    /// The application itself renders the audio.
    Original,
    /// A virtual mixer re-outputs another application's audio into this
    /// session; capturing it would duplicate or reintroduce a copy.
    Reoutput,
    /// No verified mapping. The session may still be planned, but the plan is
    /// marked unconfirmed.
    #[default]
    Unknown,
}

/// One render session of one endpoint. `instance_id` is an opaque local
/// identifier (Windows reports several sessions for one process); it is never
/// sent over the network and never logged. `image_name` is a **redacted file
/// name**, never a full path: the Windows adapter strips the user-profile
/// directory before the value reaches this model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSessionSnapshot {
    /// Windows endpoint id from `IMMDevice::GetId`.
    pub endpoint_id: String,
    /// Stable local hash of the session instance identifier.
    pub instance_id: u64,
    pub pid: u32,
    /// `FILETIME` creation time of `pid`. Together with `pid` this is the
    /// identity revalidated when the capture opens; a bare PID can be reused.
    pub creation_time: Option<u64>,
    pub state: SessionState,
    pub is_system_sounds: bool,
    /// Redacted image file name; see [`AudioSessionSnapshot`] sensitivity note.
    pub image_name: Option<String>,
    pub role: SessionRole,
}

/// One reason the plan is not a plain, fully verified capture. Notices are
/// kept as a list, not collapsed to the first string: the UI must be able to
/// state every boundary of one attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlanNotice {
    /// Active sessions existed but no root could be planned at all.
    NoPlannedAudio,
    /// One PID serves several sessions in a captured subtree.
    SharedProcess { pid: u32 },
    /// An active excluded session (system sounds or a re-output) shares a
    /// captured subtree.
    SharedExcludedAudio { pid: u32 },
    /// A verified mixer re-output was rejected as a root.
    ExcludedReoutput { pid: u32 },
    /// The session origin is not verified; it is captured as unconfirmed.
    UnverifiedOrigin { pid: u32 },
    /// The wanted subtree contains Voxhold or a verified mixer re-output and
    /// is excluded.
    UnsafeSubtree { pid: u32 },
    /// A missing parent, cycle or depth bound left a process relation unknown.
    UnknownAncestry { pid: u32 },
    /// This Voxhold process is missing from the process snapshot.
    LocalProcessMissing,
    /// The local image name is unknown, so Voxhold membership by image cannot
    /// be established.
    LocalImageUnknown,
    /// A session has no redacted image name, so its Voxhold membership is
    /// unverified.
    MissingImageName { pid: u32 },
    /// A planned session has no process creation time, so PID reuse cannot be
    /// detected at capture open.
    MissingCreationTime { pid: u32 },
}

/// The planned monitor capture. `notices` is not necessarily fatal: it names a
/// boundary the UI must state (a shared process, an unverified origin) or a
/// root rejected to keep Voxhold out of the stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapturePlan {
    pub roots: Vec<u32>,
    pub excluded_roots: Vec<u32>,
    pub notices: Vec<PlanNotice>,
}

impl CapturePlan {
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// A plan with a notice is not a plain, fully separated capture.
    pub fn is_confirmed(&self) -> bool {
        self.notices.is_empty()
    }

    /// Notices that make automatic publication unsafe. Rejecting a verified
    /// re-output is the only expected notice: the original sessions remain
    /// publishable, and the copy is deliberately outside the plan. Every other
    /// notice means an unknown origin, shared process or unknown ancestry, so
    /// the caller must fail instead of publishing a guessed mix.
    pub fn blocking_notices(&self) -> impl Iterator<Item = PlanNotice> + '_ {
        self.notices
            .iter()
            .copied()
            .filter(|notice| !matches!(notice, PlanNotice::ExcludedReoutput { .. }))
    }

    /// The plan has at least one root and no boundary that needs a live
    /// diagnosis. A rejected re-output does not block the original roots.
    pub fn is_publishable(&self) -> bool {
        !self.is_empty() && self.blocking_notices().next().is_none()
    }

    /// Active audio existed, but no safe root could be planned.
    pub fn has_missing_audio(&self) -> bool {
        self.notices.contains(&PlanNotice::NoPlannedAudio)
    }

    /// Some captured process serves several sessions.
    pub fn has_shared_process(&self) -> bool {
        self.notices
            .iter()
            .any(|notice| matches!(notice, PlanNotice::SharedProcess { .. }))
    }

    /// An excluded active session shares a captured subtree with a root.
    pub fn has_shared_excluded_audio(&self) -> bool {
        self.notices
            .iter()
            .any(|notice| matches!(notice, PlanNotice::SharedExcludedAudio { .. }))
    }

    pub fn has_unsafe_subtree(&self) -> bool {
        self.notices
            .iter()
            .any(|notice| matches!(notice, PlanNotice::UnsafeSubtree { .. }))
    }

    pub fn has_unknown_ancestry(&self) -> bool {
        self.notices
            .iter()
            .any(|notice| matches!(notice, PlanNotice::UnknownAncestry { .. }))
    }

    pub fn has_unverified_origin(&self) -> bool {
        self.notices
            .iter()
            .any(|notice| matches!(notice, PlanNotice::UnverifiedOrigin { .. }))
    }

    pub fn has_missing_creation_time(&self) -> bool {
        self.notices
            .iter()
            .any(|notice| matches!(notice, PlanNotice::MissingCreationTime { .. }))
    }

    pub fn excluded_reoutput(&self) -> impl Iterator<Item = u32> + '_ {
        self.notices.iter().filter_map(|notice| match notice {
            PlanNotice::ExcludedReoutput { pid } => Some(*pid),
            _ => None,
        })
    }
}

/// Build the monitor plan for one snapshot.
///
/// `local_pid` is this Voxhold process and `local_image_name` is its redacted
/// image file name. The local process must be present in `tree`; an absent
/// entry, a missing image or an unknown session image makes the plan
/// unconfirmed instead of silently trusting a PID. The plan is stateless: a
/// later snapshot adds a session that started during the broadcast and drops
/// one that ended. Re-enumerate and revalidate `pid` + `creation_time` at
/// capture open; do not reuse a plan across a long-lived capture blindly.
pub fn plan_monitor_capture(
    sessions: &[AudioSessionSnapshot],
    tree: &ProcessTree,
    local_pid: u32,
    local_image_name: Option<&str>,
) -> CapturePlan {
    let mut notices = BTreeSet::new();
    let local_image = local_image_name
        .map(image_name)
        .filter(|name| !name.is_empty());

    if local_image.is_none() {
        notices.insert(PlanNotice::LocalImageUnknown);
    }
    if local_pid == 0 || tree.node(local_pid).is_none() {
        notices.insert(PlanNotice::LocalProcessMissing);
    }

    let voxhold = Voxhold::build(sessions, tree, local_pid, local_image);

    // A verified re-output marks the whole PID. An original session on the same
    // PID cannot be captured without also reading the re-output copy, so the
    // PID is removed from `wanted` before roots are computed.
    let reoutput_pids: BTreeSet<u32> = sessions
        .iter()
        .filter(|session| session.role == SessionRole::Reoutput && session.pid != 0)
        .map(|session| session.pid)
        .collect();

    // Wanted sessions grouped by process; ignored sessions are kept to explain
    // an ambiguity inside a captured subtree.
    let mut wanted: BTreeMap<u32, Vec<&AudioSessionSnapshot>> = BTreeMap::new();
    let mut ignored: BTreeMap<u32, Vec<&AudioSessionSnapshot>> = BTreeMap::new();
    let mut active_seen = false;

    for session in sessions {
        if session.state == SessionState::Active {
            active_seen = true;
        }
        if session.pid == 0 || reoutput_pids.contains(&session.pid) {
            ignored.entry(session.pid).or_default().push(session);
            continue;
        }
        if session.state != SessionState::Active {
            ignored.entry(session.pid).or_default().push(session);
            continue;
        }
        if session.is_system_sounds {
            ignored.entry(session.pid).or_default().push(session);
            continue;
        }
        if voxhold.membership(session.pid) == VoxholdMembership::Yes {
            ignored.entry(session.pid).or_default().push(session);
            continue;
        }
        if session.image_name.is_none() && tree.image_name(session.pid).is_none() {
            notices.insert(PlanNotice::MissingImageName { pid: session.pid });
        }
        if session.creation_time.is_none() {
            notices.insert(PlanNotice::MissingCreationTime { pid: session.pid });
        }
        if session.role == SessionRole::Unknown {
            notices.insert(PlanNotice::UnverifiedOrigin { pid: session.pid });
        }
        wanted.entry(session.pid).or_default().push(session);
    }

    for pid in &reoutput_pids {
        notices.insert(PlanNotice::ExcludedReoutput { pid: *pid });
    }

    let wanted_pids: BTreeSet<u32> = wanted.keys().copied().collect();
    let mut roots = BTreeSet::new();
    let mut excluded_roots: BTreeSet<u32> = reoutput_pids.clone();

    for pid in &wanted_pids {
        let mut ancestors = Vec::new();
        for other in &wanted_pids {
            if other == pid {
                continue;
            }
            match tree.ancestry(*pid, *other) {
                Ancestry::Descendant => ancestors.push(*other),
                Ancestry::Unknown => {
                    notices.insert(PlanNotice::UnknownAncestry { pid: *pid });
                }
                Ancestry::Unrelated => {}
            }
        }
        // Highest (closest to the snapshot root) wanted ancestor first. All
        // wanted ancestors of one PID lie on the same chain; unknown relations
        // fall back to a stable PID order.
        ancestors.sort_by(|a, b| ancestor_order(tree, *a, *b));

        let mut merged = false;
        for ancestor in &ancestors {
            if voxhold.subtree_safety(*ancestor, tree, &reoutput_pids) == Safety::Safe {
                merged = true;
                break;
            }
        }
        if merged {
            continue;
        }

        match voxhold.subtree_safety(*pid, tree, &reoutput_pids) {
            Safety::Safe => {
                roots.insert(*pid);
            }
            Safety::Unsafe => {
                excluded_roots.insert(*pid);
                notices.insert(PlanNotice::UnsafeSubtree { pid: *pid });
            }
            Safety::Unknown => {
                excluded_roots.insert(*pid);
                notices.insert(PlanNotice::UnknownAncestry { pid: *pid });
            }
        }
    }

    if roots.is_empty() && active_seen {
        notices.insert(PlanNotice::NoPlannedAudio);
    }

    // Ambiguity is a property of the whole captured subtree, not only of the
    // root PID: a child can serve two sessions or add system sounds.
    for root in &roots {
        for pid in tree.pids() {
            if pid != *root && tree.ancestry(pid, *root) != Ancestry::Descendant {
                continue;
            }
            if wanted.get(&pid).is_some_and(|sessions| sessions.len() > 1) {
                notices.insert(PlanNotice::SharedProcess { pid });
            }
            if ignored.get(&pid).is_some_and(|sessions| {
                sessions
                    .iter()
                    .any(|session| session.state == SessionState::Active)
            }) {
                notices.insert(PlanNotice::SharedExcludedAudio { pid });
            }
        }
    }

    CapturePlan {
        roots: roots.into_iter().collect(),
        excluded_roots: excluded_roots.into_iter().collect(),
        notices: notices.into_iter().collect(),
    }
}

fn ancestor_order(tree: &ProcessTree, a: u32, b: u32) -> Ordering {
    match tree.ancestry(a, b) {
        // `a` is below `b`, so `b` is higher.
        Ancestry::Descendant => Ordering::Greater,
        _ => match tree.ancestry(b, a) {
            Ancestry::Descendant => Ordering::Less,
            _ => a.cmp(&b),
        },
    }
}

/// The set of processes that must never be captured: this process, every
/// process with the Voxhold image (from the process tree **or** a session
/// image) and every known descendant of one of them.
struct Voxhold {
    members: BTreeSet<u32>,
    /// Process ids whose membership cannot be decided because a parent is
    /// missing, a cycle was found or the depth bound was hit.
    unknown: BTreeSet<u32>,
}

impl Voxhold {
    fn build(
        sessions: &[AudioSessionSnapshot],
        tree: &ProcessTree,
        local_pid: u32,
        local_image: Option<&str>,
    ) -> Self {
        let mut seeds = BTreeSet::new();
        if local_pid != 0 {
            seeds.insert(local_pid);
        }
        for pid in tree.pids() {
            if same_image(tree.image_name(pid), local_image) {
                seeds.insert(pid);
            }
        }
        for session in sessions {
            if same_image(session.image_name.as_deref().map(image_name), local_image) {
                seeds.insert(session.pid);
            }
        }

        let mut members = seeds.clone();
        let mut unknown = BTreeSet::new();
        for pid in tree.pids() {
            if seeds.contains(&pid) {
                continue;
            }
            let mut inside = false;
            let mut unsure = false;
            for seed in &seeds {
                match tree.ancestry(pid, *seed) {
                    Ancestry::Descendant => {
                        inside = true;
                        break;
                    }
                    Ancestry::Unknown => unsure = true,
                    Ancestry::Unrelated => {}
                }
            }
            if inside {
                members.insert(pid);
            } else if unsure {
                unknown.insert(pid);
            }
        }
        // A session can name a process that the process snapshot did not
        // return (it exited between the two snapshots). Its membership is
        // unknown unless its image already identified it.
        for session in sessions {
            if session.pid != 0
                && tree.node(session.pid).is_none()
                && !members.contains(&session.pid)
            {
                unknown.insert(session.pid);
            }
        }

        Self { members, unknown }
    }

    fn membership(&self, pid: u32) -> VoxholdMembership {
        if self.members.contains(&pid) {
            VoxholdMembership::Yes
        } else if self.unknown.contains(&pid) {
            VoxholdMembership::Unknown
        } else {
            VoxholdMembership::No
        }
    }

    /// `Safe` means every known process in the subtree is outside Voxhold and
    /// outside a verified re-output PID. `Unsafe` means a blocker is inside.
    /// `Unknown` means at least one relation could not be decided.
    fn subtree_safety(&self, root: u32, tree: &ProcessTree, reoutput: &BTreeSet<u32>) -> Safety {
        if self.members.contains(&root) || reoutput.contains(&root) {
            return Safety::Unsafe;
        }
        if self.unknown.contains(&root) {
            return Safety::Unknown;
        }
        let mut unsure = false;
        for target in self.members.iter().chain(self.unknown.iter()) {
            // An out-of-tree target cannot be a known descendant; if it were
            // the root itself, the checks above already caught it.
            if tree.node(*target).is_none() {
                continue;
            }
            match tree.subtree_relation(root, *target) {
                Ancestry::Descendant => {
                    return if self.members.contains(target) {
                        Safety::Unsafe
                    } else {
                        Safety::Unknown
                    };
                }
                Ancestry::Unknown => unsure = true,
                Ancestry::Unrelated => {}
            }
        }
        for target in reoutput {
            // The re-output PID is already excluded from roots; a root that
            // contains it would still capture the copy through its subtree.
            if tree.node(*target).is_none() {
                continue;
            }
            match tree.subtree_relation(root, *target) {
                Ancestry::Descendant => return Safety::Unsafe,
                Ancestry::Unknown => unsure = true,
                Ancestry::Unrelated => {}
            }
        }
        if unsure {
            Safety::Unknown
        } else {
            Safety::Safe
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Safety {
    Safe,
    Unsafe,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoxholdMembership {
    Yes,
    No,
    Unknown,
}

fn same_image(candidate: Option<&str>, local: Option<&str>) -> bool {
    match (candidate, local) {
        (Some(candidate), Some(local)) => candidate.eq_ignore_ascii_case(local),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_audio::process_tree::ProcessNode;

    const LOCAL: u32 = 9_999;
    const LOCAL_IMAGE: &str = "C:\\Voxhold\\voxhold-native-rust.exe";

    fn session(instance_id: u64, pid: u32) -> AudioSessionSnapshot {
        AudioSessionSnapshot {
            endpoint_id: "endpoint-1".into(),
            instance_id,
            pid,
            creation_time: Some(1_000 + u64::from(pid)),
            state: SessionState::Active,
            is_system_sounds: false,
            image_name: Some(format!("app{pid}.exe")),
            role: SessionRole::Original,
        }
    }

    fn node(pid: u32, parent: u32) -> ProcessNode {
        ProcessNode {
            pid,
            parent,
            image_name: Some(format!("app{pid}.exe")),
            creation_time: Some(1_000 + u64::from(pid)),
        }
    }

    fn trees(nodes: &[(u32, u32)]) -> ProcessTree {
        let mut all = nodes
            .iter()
            .map(|(pid, parent)| node(*pid, *parent))
            .collect::<Vec<_>>();
        all.push(ProcessNode {
            pid: LOCAL,
            parent: 0,
            image_name: Some("voxhold-native-rust.exe".into()),
            creation_time: Some(1),
        });
        ProcessTree::new(all)
    }

    fn plan(sessions: &[AudioSessionSnapshot], nodes: &[(u32, u32)]) -> CapturePlan {
        plan_monitor_capture(sessions, &trees(nodes), LOCAL, Some(LOCAL_IMAGE))
    }

    #[test]
    fn a_parent_and_child_with_sessions_produce_one_root() {
        let result = plan(&[session(1, 100), session(2, 150)], &[(100, 0), (150, 100)]);
        assert_eq!(result.roots, vec![100]);
        assert!(result.excluded_roots.is_empty());
        assert!(result.is_confirmed(), "{result:?}");
    }

    #[test]
    fn disjoint_siblings_produce_two_roots() {
        let result = plan(
            &[session(1, 100), session(2, 200)],
            &[(50, 0), (100, 50), (200, 50)],
        );
        assert_eq!(result.roots, vec![100, 200]);
        assert!(result.is_confirmed(), "{result:?}");
    }

    #[test]
    fn the_highest_safe_wanted_ancestor_is_kept_and_an_unsafe_parent_is_excluded() {
        // PID 10 has a session but contains Voxhold 20 and game 30. PID 30 is
        // still safe on its own, so only 30 is captured.
        let mut voxhold = node(20, 10);
        voxhold.image_name = Some("voxhold-native-rust.exe".into());
        let mut game = node(30, 10);
        game.image_name = Some("game.exe".into());
        let tree = ProcessTree::new([node(10, 0), voxhold, game]);
        let mut original = session(1, 10);
        original.image_name = Some("launcher.exe".into());
        let mut child = session(2, 30);
        child.image_name = Some("game.exe".into());

        let result = plan_monitor_capture(&[original, child], &tree, 20, Some(LOCAL_IMAGE));
        assert_eq!(result.roots, vec![30]);
        assert_eq!(result.excluded_roots, vec![10]);
        assert!(result.has_unsafe_subtree(), "{result:?}");
    }

    #[test]
    fn a_safe_child_under_an_unsafe_parent_keeps_the_child() {
        let mut voxhold = node(21, 10);
        voxhold.image_name = Some("voxhold-native-rust.exe".into());
        let tree = ProcessTree::new([node(10, 0), voxhold, node(30, 10)]);
        let result = plan_monitor_capture(
            &[session(1, 10), session(2, 30)],
            &tree,
            21,
            Some(LOCAL_IMAGE),
        );
        assert_eq!(result.roots, vec![30]);
        assert_eq!(result.excluded_roots, vec![10]);
    }

    #[test]
    fn a_mixer_reoutput_is_rejected_and_the_original_app_stays() {
        let mut copy = session(2, 200);
        copy.role = SessionRole::Reoutput;
        copy.image_name = Some("Voicemeeter.exe".into());
        let result = plan(&[session(1, 100), copy], &[(100, 0), (200, 0)]);
        assert_eq!(result.roots, vec![100]);
        assert_eq!(result.excluded_roots, vec![200]);
        assert_eq!(result.excluded_reoutput().collect::<Vec<_>>(), vec![200]);
        assert!(!result.is_confirmed());
        assert!(
            result.is_publishable(),
            "a rejected re-output leaves the original roots publishable"
        );
        assert_eq!(result.blocking_notices().count(), 0);
    }

    #[test]
    fn a_reoutput_and_original_on_the_same_pid_are_not_planned() {
        let original = session(1, 200);
        let mut reoutput = session(2, 200);
        reoutput.role = SessionRole::Reoutput;
        let result = plan(&[original, reoutput], &[(200, 0)]);
        assert!(result.roots.is_empty(), "{result:?}");
        assert_eq!(result.excluded_roots, vec![200]);
        assert!(
            result
                .notices
                .contains(&PlanNotice::ExcludedReoutput { pid: 200 })
        );
        assert_eq!(result.excluded_reoutput().collect::<Vec<_>>(), vec![200]);
        assert!(result.has_missing_audio(), "{result:?}");
        assert!(!result.has_shared_process(), "{result:?}");
        assert!(!result.has_shared_excluded_audio(), "{result:?}");
    }

    #[test]
    fn a_reoutput_descendant_excludes_its_captured_parent() {
        let mut reoutput = session(2, 150);
        reoutput.role = SessionRole::Reoutput;
        let result = plan(&[session(1, 100), reoutput], &[(100, 0), (150, 100)]);
        assert!(result.roots.is_empty(), "{result:?}");
        assert_eq!(result.excluded_roots, vec![100, 150]);
        assert!(result.has_unsafe_subtree(), "{result:?}");
    }

    #[test]
    fn an_unknown_session_origin_is_planned_but_unconfirmed() {
        let mut unknown = session(1, 100);
        unknown.role = SessionRole::Unknown;
        let result = plan(&[unknown], &[(100, 0)]);
        assert_eq!(result.roots, vec![100]);
        assert!(result.has_unverified_origin(), "{result:?}");
        assert!(!result.is_confirmed());
        assert!(!result.is_publishable(), "an unknown origin must block");
    }

    #[test]
    fn a_voxhold_session_marks_the_whole_pid_and_its_child_as_voxhold() {
        // PID 100 has one Voxhold-image session and one normal session. Even
        // the normal session must not be captured, and the child 150 is a
        // descendant of that PID.
        let mut voxhold = session(1, 100);
        voxhold.image_name = Some("voxhold-native-rust.exe".into());
        let result = plan(
            &[voxhold, session(2, 100), session(3, 150)],
            &[(100, 0), (150, 100)],
        );
        assert!(result.roots.is_empty());
        assert!(result.excluded_roots.is_empty());
        assert!(result.has_missing_audio(), "{result:?}");
    }

    #[test]
    fn a_session_image_alone_can_mark_voxhold() {
        // The process tree does not name the Voxhold image, but its session
        // does. That is enough to exclude the PID and its child.
        let mut voxhold = session(1, 300);
        voxhold.image_name = Some("C:\\Voxhold\\voxhold-native-rust.exe".into());
        let tree = trees(&[(300, 0), (150, 300)]);
        let result =
            plan_monitor_capture(&[voxhold, session(2, 150)], &tree, LOCAL, Some(LOCAL_IMAGE));
        assert!(result.roots.is_empty(), "{result:?}");
        assert!(result.excluded_roots.is_empty(), "{result:?}");
        assert!(result.has_missing_audio(), "{result:?}");
    }

    #[test]
    fn a_tree_image_voxhold_marks_the_whole_pid_and_descendants() {
        let mut local = node(LOCAL, 0);
        local.image_name = Some("voxhold-native-rust.exe".into());
        let mut voxhold = node(300, 0);
        voxhold.image_name = Some("voxhold-native-rust.exe".into());
        let tree = ProcessTree::new([local, voxhold, node(150, 300)]);
        let result = plan_monitor_capture(
            &[session(1, 300), session(2, 150)],
            &tree,
            LOCAL,
            Some(LOCAL_IMAGE),
        );
        assert!(result.roots.is_empty(), "{result:?}");
        assert!(result.excluded_roots.is_empty(), "{result:?}");
        assert!(result.has_missing_audio(), "{result:?}");
    }

    #[test]
    fn a_non_local_voxhold_image_root_is_rejected() {
        let mut voxhold = node(300, 0);
        voxhold.image_name = Some("VOXHOLD-NATIVE-RUST.EXE".into());
        let mut local = node(500, 0);
        local.image_name = Some("voxhold-native-rust.exe".into());
        let tree = ProcessTree::new([node(100, 0), voxhold, local]);
        let result = plan_monitor_capture(
            &[session(1, 100), session(2, 300)],
            &tree,
            500,
            Some(LOCAL_IMAGE),
        );
        assert_eq!(result.roots, vec![100]);
        // PID 300 is a Voxhold-only PID, not a rejected wanted root: it is
        // ignored as Voxhold and appears in neither capture list.
        assert!(!result.roots.contains(&300), "{result:?}");
        assert!(!result.excluded_roots.contains(&300), "{result:?}");
        assert!(result.is_confirmed(), "{result:?}");
    }

    #[test]
    fn a_child_with_two_active_sessions_is_a_shared_process_notice() {
        let result = plan(
            &[session(1, 100), session(2, 150), session(3, 150)],
            &[(100, 0), (150, 100)],
        );
        assert_eq!(result.roots, vec![100]);
        assert!(result.has_shared_process(), "{result:?}");
        assert!(!result.is_publishable(), "{result:?}");
        assert!(
            result
                .notices
                .contains(&PlanNotice::SharedProcess { pid: 150 })
        );
    }

    #[test]
    fn a_child_with_active_system_sounds_is_a_shared_excluded_audio_notice() {
        let mut sounds = session(2, 150);
        sounds.is_system_sounds = true;
        let result = plan(&[session(1, 100), sounds], &[(100, 0), (150, 100)]);
        assert_eq!(result.roots, vec![100]);
        assert!(result.has_shared_excluded_audio(), "{result:?}");
        assert!(
            result
                .notices
                .contains(&PlanNotice::SharedExcludedAudio { pid: 150 })
        );
    }

    #[test]
    fn a_missing_parent_makes_the_process_unknown_and_excludes_it() {
        let result = plan(&[session(1, 150)], &[(150, 999)]);
        assert!(result.roots.is_empty());
        assert_eq!(result.excluded_roots, vec![150]);
        assert!(result.has_unknown_ancestry(), "{result:?}");
    }

    #[test]
    fn a_session_pid_absent_from_the_process_snapshot_is_excluded() {
        let result = plan(&[session(1, 250)], &[(100, 0)]);
        assert!(result.roots.is_empty());
        assert_eq!(result.excluded_roots, vec![250]);
        assert!(result.has_unknown_ancestry(), "{result:?}");
    }

    #[test]
    fn a_local_pid_absent_from_the_snapshot_is_unconfirmed() {
        let tree = ProcessTree::new([node(100, 0)]);
        let result = plan_monitor_capture(&[session(1, 100)], &tree, LOCAL, Some(LOCAL_IMAGE));
        assert_eq!(result.roots, vec![100]);
        assert!(result.notices.contains(&PlanNotice::LocalProcessMissing));
        assert!(!result.is_confirmed(), "{result:?}");
    }

    #[test]
    fn an_absent_local_image_is_unconfirmed() {
        let result = plan_monitor_capture(&[session(1, 100)], &trees(&[(100, 0)]), LOCAL, None);
        assert_eq!(result.roots, vec![100]);
        assert!(result.notices.contains(&PlanNotice::LocalImageUnknown));
        assert!(!result.is_confirmed(), "{result:?}");
    }

    #[test]
    fn an_absent_session_image_and_absent_tree_image_is_unconfirmed() {
        let mut unknown = session(1, 100);
        unknown.image_name = None;
        // Keep the local node so this test isolates the missing session image.
        let full = trees(&[(100, 0)]);
        let nodes = full.pids().map(|pid| {
            let node = full.node(pid).expect("node").clone();
            if pid == 100 {
                ProcessNode {
                    image_name: None,
                    ..node
                }
            } else {
                node
            }
        });
        let tree = ProcessTree::new(nodes);
        let result = plan_monitor_capture(&[unknown], &tree, LOCAL, Some(LOCAL_IMAGE));
        assert_eq!(result.roots, vec![100]);
        assert!(
            result
                .notices
                .contains(&PlanNotice::MissingImageName { pid: 100 })
        );
        assert!(!result.is_confirmed(), "{result:?}");
    }

    #[test]
    fn a_missing_creation_time_is_unconfirmed() {
        let mut session = session(1, 100);
        session.creation_time = None;
        let result = plan(&[session], &[(100, 0)]);
        assert_eq!(result.roots, vec![100]);
        assert!(
            result
                .notices
                .contains(&PlanNotice::MissingCreationTime { pid: 100 })
        );
        assert!(result.has_missing_creation_time(), "{result:?}");
        assert!(!result.is_confirmed(), "{result:?}");
        assert!(!result.is_publishable(), "{result:?}");
    }

    #[test]
    fn multiple_notices_are_all_kept() {
        let mut unknown = session(1, 100);
        unknown.role = SessionRole::Unknown;
        let mut sounds = session(2, 150);
        sounds.is_system_sounds = true;
        let result = plan(
            &[unknown, session(3, 150), session(4, 150), sounds],
            &[(100, 0), (150, 100)],
        );
        assert_eq!(result.roots, vec![100]);
        assert!(result.has_unverified_origin(), "{result:?}");
        assert!(result.has_shared_process(), "{result:?}");
        assert!(result.has_shared_excluded_audio(), "{result:?}");
        assert!(result.notices.len() >= 3, "{result:?}");
    }

    #[test]
    fn reverse_input_order_produces_the_same_plan() {
        let mut reoutput = session(9, 200);
        reoutput.role = SessionRole::Reoutput;
        reoutput.image_name = Some("Voicemeeter.exe".into());
        let sessions = [session(1, 100), session(2, 150), reoutput];
        let nodes = [(100, 0), (150, 100), (200, 0)];
        let forward = plan(&sessions, &nodes);
        let mut reversed = sessions;
        reversed.reverse();
        let backward = plan(&reversed, &nodes);
        assert_eq!(forward, backward);
    }

    #[test]
    fn a_plan_with_only_excluded_sessions_has_no_roots_and_reports_missing_audio() {
        let mut reoutput = session(1, 200);
        reoutput.role = SessionRole::Reoutput;
        let result = plan(&[reoutput], &[(200, 0)]);
        assert!(result.roots.is_empty());
        assert_eq!(result.excluded_roots, vec![200]);
        assert!(result.has_missing_audio(), "{result:?}");
        assert!(!result.has_shared_process(), "{result:?}");
        assert!(!result.has_shared_excluded_audio(), "{result:?}");
        assert!(
            result
                .notices
                .contains(&PlanNotice::ExcludedReoutput { pid: 200 })
        );
    }

    #[test]
    fn a_parent_cycle_is_unknown_and_not_a_pair_of_roots() {
        let result = plan(&[session(1, 10), session(2, 11)], &[(10, 11), (11, 10)]);
        assert!(result.roots.is_empty(), "{result:?}");
        assert_eq!(result.excluded_roots, vec![10, 11]);
        assert!(result.has_unknown_ancestry(), "{result:?}");
    }

    #[test]
    fn a_parent_of_zero_is_a_normal_snapshot_root() {
        let result = plan(&[session(1, 100)], &[(100, 0)]);
        assert_eq!(result.roots, vec![100]);
        assert!(result.is_confirmed(), "{result:?}");
    }

    #[test]
    fn a_late_child_session_joins_the_real_parent_tree() {
        let tree = trees(&[(100, 0), (150, 100)]);
        let first = plan_monitor_capture(&[session(1, 100)], &tree, LOCAL, Some(LOCAL_IMAGE));
        assert_eq!(first.roots, vec![100]);

        let later = plan_monitor_capture(
            &[session(1, 100), session(2, 150)],
            &tree,
            LOCAL,
            Some(LOCAL_IMAGE),
        );
        assert_eq!(
            later.roots,
            vec![100],
            "a child that starts playing later is already inside the parent tree"
        );
        assert!(
            tree.ancestry(150, 100) == Ancestry::Descendant,
            "the fixture must contain a real child relation"
        );
    }

    #[test]
    fn an_expired_or_inactive_session_is_dropped_from_a_later_plan() {
        let mut expired = session(2, 200);
        expired.state = SessionState::Expired;
        let mut inactive = session(3, 300);
        inactive.state = SessionState::Inactive;
        let tree = trees(&[(100, 0), (200, 0), (300, 0), (400, 0)]);
        let first = plan_monitor_capture(
            &[session(1, 100), expired, inactive],
            &tree,
            LOCAL,
            Some(LOCAL_IMAGE),
        );
        assert_eq!(first.roots, vec![100]);

        let later = plan_monitor_capture(
            &[session(1, 100), session(4, 400)],
            &tree,
            LOCAL,
            Some(LOCAL_IMAGE),
        );
        assert_eq!(
            later.roots,
            vec![100, 400],
            "a session that starts during the broadcast is planned"
        );
    }

    #[test]
    fn system_sounds_and_pid_zero_are_ignored() {
        let mut sounds = session(1, 100);
        sounds.is_system_sounds = true;
        let result = plan(
            &[sounds, session(2, 0), session(3, 200)],
            &[(100, 0), (200, 0)],
        );
        assert_eq!(result.roots, vec![200]);
    }
}
