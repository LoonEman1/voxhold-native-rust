//! Pure capture plan for a monitor share.
//!
//! A virtual mixer (FxSound, Voicemeeter) may re-output an application stream
//! into another process. Capturing the whole default endpoint then carries the
//! same sound twice. The monitor scope instead captures the **original** render
//! sessions of the applications, one process-loopback client per deduplicated
//! process-tree root. This module only decides which roots are safe to capture;
//! it never opens a device, so every rule is testable without Windows.
//!
//! Rules:
//! - only active, non-system-sounds sessions are planned;
//! - this process and every Voxhold process are excluded, including their
//!   descendants;
//! - a root whose subtree contains Voxhold is rejected, because process
//!   loopback would also capture the voice;
//! - a child root inside another planned root is merged, so a child process is
//!   never read twice;
//! - disjoint applications stay separate roots;
//! - several sessions of one process are reported as unconfirmed: Windows
//!   process loopback cannot split tabs or windows inside a shared process;
//! - the result is sorted by process id for deterministic capture.

use super::process_tree::{ProcessTree, image_name};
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

/// One render session of the default endpoint. `instance_id` is an opaque
/// local identifier (Windows reports several sessions for one process); it is
/// never sent over the network and never logged. `image_path` is used only to
/// recognise Voxhold, never to show a personal name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSessionSnapshot {
    pub instance_id: u64,
    pub pid: u32,
    pub state: SessionState,
    pub is_system_sounds: bool,
    pub image_path: Option<String>,
}

/// The planned monitor capture. `unconfirmed_reason` is not necessarily fatal:
/// it names a boundary the UI must state (a shared process) or a root that was
/// rejected to keep Voxhold out of the stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapturePlan {
    pub roots: Vec<u32>,
    pub excluded_roots: Vec<u32>,
    pub unconfirmed_reason: Option<String>,
}

impl CapturePlan {
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// A plan with a reason is not a plain, fully separated capture.
    pub fn is_confirmed(&self) -> bool {
        self.unconfirmed_reason.is_none()
    }
}

/// Build the monitor plan for one snapshot.
///
/// `local_pid` is this Voxhold process; `local_image_path` is its own image
/// path when available. The plan is stateless: a later snapshot adds a session
/// that started during the broadcast and drops one that ended.
pub fn plan_monitor_capture(
    sessions: &[AudioSessionSnapshot],
    tree: &ProcessTree,
    local_pid: u32,
    local_image_path: Option<&str>,
) -> CapturePlan {
    let voxhold_image = local_image_path.map(image_name);
    let voxhold_pids = voxhold_processes(tree, local_pid, voxhold_image);

    // Wanted sessions grouped by process; ignored sessions are kept only to
    // explain an ambiguity of the same process.
    let mut wanted: BTreeMap<u32, Vec<&AudioSessionSnapshot>> = BTreeMap::new();
    let mut ignored: BTreeMap<u32, Vec<&AudioSessionSnapshot>> = BTreeMap::new();
    for session in sessions {
        if is_ignored(session, tree, local_pid, &voxhold_pids, voxhold_image) {
            ignored.entry(session.pid).or_default().push(session);
        } else {
            wanted.entry(session.pid).or_default().push(session);
        }
    }

    // Remove every root that is already inside another planned root's tree.
    // A malformed mutual relation (a cycle) is not treated as "covered" in
    // both directions: both processes stay and the plan remains deterministic.
    let candidates: BTreeSet<u32> = wanted.keys().copied().collect();
    let mut roots = BTreeSet::new();
    for pid in &candidates {
        let covered = candidates.iter().any(|other| {
            other != pid && tree.is_descendant(*pid, *other) && !tree.is_descendant(*other, *pid)
        });
        if !covered {
            roots.insert(*pid);
        }
    }

    let mut excluded_roots = BTreeSet::new();
    let mut confirmed_roots = BTreeSet::new();
    let mut reasons = Vec::new();
    for root in roots {
        if voxhold_pids
            .iter()
            .any(|voxhold| *voxhold != root && tree.subtree_contains(root, *voxhold))
        {
            excluded_roots.insert(root);
            reasons.push(format!(
                "Дерево процесса PID {root} содержит Voxhold; захват отклонён, чтобы голос Voxhold не попал в эфир."
            ));
            continue;
        }
        if wanted.get(&root).is_some_and(|sessions| sessions.len() > 1) {
            reasons.push(format!(
                "PID {root} обслуживает несколько звуковых сессий; Windows не разделяет вкладки или окна внутри одного процесса."
            ));
        }
        if ignored.get(&root).is_some_and(|sessions| {
            sessions
                .iter()
                .any(|session| session.state == SessionState::Active)
        }) {
            reasons.push(format!(
                "PID {root} содержит звук, который нельзя исключить отдельно от программы (системные звуки или звук Voxhold)."
            ));
        }
        confirmed_roots.insert(root);
    }

    CapturePlan {
        roots: confirmed_roots.into_iter().collect(),
        excluded_roots: excluded_roots.into_iter().collect(),
        unconfirmed_reason: reasons.into_iter().next(),
    }
}

fn is_ignored(
    session: &AudioSessionSnapshot,
    tree: &ProcessTree,
    local_pid: u32,
    voxhold_pids: &BTreeSet<u32>,
    voxhold_image: Option<&str>,
) -> bool {
    session.pid == 0
        || session.state != SessionState::Active
        || session.is_system_sounds
        || voxhold_pids.contains(&session.pid)
        || session.pid == local_pid
        || session
            .image_path
            .as_deref()
            .map(image_name)
            .is_some_and(|name| same_image(Some(name), voxhold_image))
        || voxhold_pids
            .iter()
            .any(|voxhold| tree.is_descendant(session.pid, *voxhold))
}

/// Every process that is Voxhold: this process, a process with the same image
/// and every descendant of one of them.
fn voxhold_processes(
    tree: &ProcessTree,
    local_pid: u32,
    voxhold_image: Option<&str>,
) -> BTreeSet<u32> {
    let mut roots: BTreeSet<u32> = tree
        .pids()
        .filter(|pid| {
            *pid == local_pid || same_image(tree.image_path(*pid).map(image_name), voxhold_image)
        })
        .collect();
    if local_pid != 0 {
        roots.insert(local_pid);
    }
    let mut all = roots.clone();
    for pid in tree.pids() {
        if roots.iter().any(|root| tree.subtree_contains(*root, pid)) {
            all.insert(pid);
        }
    }
    all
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

    fn session(instance_id: u64, pid: u32) -> AudioSessionSnapshot {
        AudioSessionSnapshot {
            instance_id,
            pid,
            state: SessionState::Active,
            is_system_sounds: false,
            image_path: Some(format!("C:\\Apps\\app{pid}.exe")),
        }
    }

    fn node(pid: u32, parent: u32) -> ProcessNode {
        ProcessNode {
            pid,
            parent,
            image_path: Some(format!("C:\\Apps\\app{pid}.exe")),
        }
    }

    fn tree(nodes: &[(u32, u32)]) -> ProcessTree {
        ProcessTree::new(nodes.iter().map(|(pid, parent)| node(*pid, *parent)))
    }

    #[test]
    fn a_parent_and_child_with_sessions_produce_one_root() {
        let plan = plan_monitor_capture(
            &[session(1, 100), session(2, 150)],
            &tree(&[(100, 0), (150, 100)]),
            9_999,
            None,
        );
        assert_eq!(plan.roots, vec![100]);
        assert!(plan.excluded_roots.is_empty());
        assert!(plan.is_confirmed());
    }

    #[test]
    fn disjoint_siblings_produce_two_roots() {
        let plan = plan_monitor_capture(
            &[session(1, 100), session(2, 200)],
            &tree(&[(50, 0), (100, 50), (200, 50)]),
            9_999,
            None,
        );
        assert_eq!(plan.roots, vec![100, 200]);
        assert!(plan.is_confirmed());
    }

    #[test]
    fn a_root_whose_subtree_contains_voxhold_is_rejected() {
        let mut voxhold = node(500, 100);
        voxhold.image_path = Some("C:\\Voxhold\\voxhold-native-rust.exe".into());
        let tree = ProcessTree::new([node(100, 0), voxhold]);
        let plan = plan_monitor_capture(&[session(1, 100)], &tree, 500, None);
        assert!(plan.roots.is_empty());
        assert_eq!(plan.excluded_roots, vec![100]);
        assert!(
            plan.unconfirmed_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("Voxhold")),
            "{plan:?}"
        );
    }

    #[test]
    fn a_voxhold_descendant_session_is_not_planned() {
        let mut child = node(150, 500);
        child.image_path = Some("C:\\Voxhold\\helper.exe".into());
        let tree = ProcessTree::new([node(500, 0), child]);
        let plan = plan_monitor_capture(
            &[session(1, 500), session(2, 150)],
            &tree,
            500,
            Some("C:\\Voxhold\\voxhold-native-rust.exe"),
        );
        assert!(plan.roots.is_empty());
        assert!(plan.excluded_roots.is_empty());
    }

    #[test]
    fn a_late_child_session_joins_the_parent_root_without_a_second_root() {
        let tree = tree(&[(100, 0), (150, 100)]);
        let first = plan_monitor_capture(&[session(1, 100)], &tree, 9_999, None);
        assert_eq!(first.roots, vec![100]);

        let later = plan_monitor_capture(&[session(1, 100), session(2, 150)], &tree, 9_999, None);
        assert_eq!(
            later.roots,
            vec![100],
            "a child that starts playing later is already inside the parent tree"
        );
    }

    #[test]
    fn an_expired_or_inactive_session_is_dropped_from_a_later_plan() {
        let mut expired = session(2, 200);
        expired.state = SessionState::Expired;
        let mut inactive = session(3, 300);
        inactive.state = SessionState::Inactive;
        let plan = plan_monitor_capture(
            &[session(1, 100), expired, inactive],
            &tree(&[(100, 0), (200, 0), (300, 0)]),
            9_999,
            None,
        );
        assert_eq!(plan.roots, vec![100]);

        let later =
            plan_monitor_capture(&[session(1, 100), session(4, 400)], &tree(&[]), 9_999, None);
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
        let plan = plan_monitor_capture(
            &[sounds, session(2, 0), session(3, 200)],
            &tree(&[(100, 0), (200, 0)]),
            9_999,
            None,
        );
        assert_eq!(plan.roots, vec![200]);
    }

    #[test]
    fn a_shared_browser_process_is_one_root_with_an_unconfirmed_boundary() {
        let plan = plan_monitor_capture(
            &[session(11, 100), session(12, 100)],
            &tree(&[(100, 0)]),
            9_999,
            None,
        );
        assert_eq!(plan.roots, vec![100]);
        assert!(
            plan.unconfirmed_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("несколько")),
            "{plan:?}"
        );
        assert!(!plan.is_confirmed());
    }

    #[test]
    fn a_process_with_an_excluded_active_session_is_reported_as_ambiguous() {
        let mut sounds = session(2, 100);
        sounds.is_system_sounds = true;
        let plan =
            plan_monitor_capture(&[session(1, 100), sounds], &tree(&[(100, 0)]), 9_999, None);
        assert_eq!(plan.roots, vec![100]);
        assert!(
            plan.unconfirmed_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("нельзя исключить")),
            "{plan:?}"
        );
    }

    #[test]
    fn a_parent_cycle_stays_deterministic_and_does_not_loop() {
        let plan = plan_monitor_capture(
            &[session(1, 10), session(2, 11)],
            &tree(&[(10, 11), (11, 10)]),
            9_999,
            None,
        );
        assert_eq!(plan.roots, vec![10, 11]);
    }

    #[test]
    fn a_voxhold_process_with_the_same_image_is_excluded_even_without_a_pid() {
        let mut other = node(300, 0);
        other.image_path = Some("C:\\Voxhold\\VOXHOLD-NATIVE-RUST.EXE".into());
        let tree = ProcessTree::new([node(100, 0), other]);
        let plan = plan_monitor_capture(
            &[session(1, 100), session(2, 300)],
            &tree,
            500,
            Some("C:\\Voxhold\\voxhold-native-rust.exe"),
        );
        assert_eq!(plan.roots, vec![100]);
    }
}
