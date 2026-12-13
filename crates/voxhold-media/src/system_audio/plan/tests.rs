//! Unit tests for the pure monitor capture plan.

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
    let tree = trees(&[(300, 0), (350, 300)]);
    let result = plan_monitor_capture(&[voxhold, session(2, 350)], &tree, LOCAL, Some(LOCAL_IMAGE));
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
    let tree = ProcessTree::new([local, voxhold, node(350, 300)]);
    let result = plan_monitor_capture(
        &[session(1, 300), session(2, 350)],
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
fn a_root_with_two_active_sessions_is_a_non_blocking_shared_process_notice() {
    let result = plan(&[session(1, 100), session(2, 100)], &[(100, 0)]);
    assert_eq!(result.roots, vec![100]);
    assert!(result.has_shared_process(), "{result:?}");
    assert!(!result.is_confirmed(), "{result:?}");
    assert!(
        result.is_publishable(),
        "a multi-session original app is still captured once: {result:?}"
    );
    assert!(
        result
            .notices
            .contains(&PlanNotice::SharedProcess { pid: 100 })
    );
}

#[test]
fn a_root_with_active_system_sounds_is_a_shared_excluded_audio_notice() {
    let mut sounds = session(2, 100);
    sounds.is_system_sounds = true;
    let result = plan(&[session(1, 100), sounds], &[(100, 0)]);
    assert_eq!(result.roots, vec![100]);
    assert!(result.has_shared_excluded_audio(), "{result:?}");
    assert!(!result.is_publishable(), "{result:?}");
    assert!(
        result
            .notices
            .contains(&PlanNotice::SharedExcludedAudio { pid: 100 })
    );
}

#[test]
fn a_child_with_two_active_sessions_is_a_non_blocking_shared_process_notice() {
    let result = plan(
        &[session(1, 100), session(2, 150), session(3, 150)],
        &[(100, 0), (150, 100)],
    );
    assert_eq!(result.roots, vec![100]);
    assert!(result.has_shared_process(), "{result:?}");
    assert!(!result.is_confirmed(), "{result:?}");
    assert!(
        result.is_publishable(),
        "a child with multiple original sessions does not block the root: {result:?}"
    );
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
fn an_exited_parent_like_userinit_keeps_unrelated_desktop_apps_confirmed() {
    // Explorer (100) and game (150) often point to exited userinit/launchers
    // (999/888) on real Windows desktops; that must not mark the plan unknown.
    let tree = ProcessTree::new([
        node(LOCAL, 100),
        node(100, 999),
        node(150, 888),
        node(200, 150),
    ]);
    let result = plan_monitor_capture(
        &[session(1, 150), session(2, 200)],
        &tree,
        LOCAL,
        Some(LOCAL_IMAGE),
    );
    assert_eq!(result.roots, vec![150]);
    assert!(result.excluded_roots.is_empty());
    assert!(result.is_confirmed(), "{result:?}");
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
fn a_missing_creation_time_excludes_the_elevated_pid_without_blocking_confirmed_roots() {
    let mut elevated = session(1, 100);
    elevated.creation_time = None;
    let only_elevated = plan(&[elevated.clone()], &[(100, 0)]);
    assert!(only_elevated.roots.is_empty());
    assert_eq!(only_elevated.excluded_roots, vec![100]);
    assert!(
        only_elevated
            .notices
            .contains(&PlanNotice::MissingCreationTime { pid: 100 })
    );
    assert!(
        only_elevated.has_missing_creation_time(),
        "{only_elevated:?}"
    );
    assert!(!only_elevated.is_confirmed(), "{only_elevated:?}");
    assert!(!only_elevated.is_publishable(), "{only_elevated:?}");

    let with_confirmed = plan(&[elevated, session(2, 200)], &[(100, 0), (200, 0)]);
    assert_eq!(with_confirmed.roots, vec![200]);
    assert_eq!(with_confirmed.excluded_roots, vec![100]);
    assert!(with_confirmed.is_publishable(), "{with_confirmed:?}");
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
    let mut n10 = node(10, 11);
    n10.creation_time = Some(1_000);
    let mut n11 = node(11, 10);
    n11.creation_time = Some(1_000);
    let mut s1 = session(1, 10);
    s1.creation_time = Some(1_000);
    let mut s2 = session(2, 11);
    s2.creation_time = Some(1_000);
    let tree = ProcessTree::new([
        n10,
        n11,
        ProcessNode {
            pid: LOCAL,
            parent: 0,
            image_name: Some("voxhold-native-rust.exe".into()),
            creation_time: Some(1),
        },
    ]);
    let result = plan_monitor_capture(&[s1, s2], &tree, LOCAL, Some(LOCAL_IMAGE));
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
