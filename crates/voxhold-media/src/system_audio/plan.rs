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

/// Verified origin of one render session. The Windows adapter marks a known
/// re-output executable as `Reoutput` and every other readable image as
/// `Original`; an unreadable image stays `Unknown`. A readable image that is
/// not in the known mixer list is treated as an original, so an unrecognized
/// mixer remains a documented limitation, not a guessed re-output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionRole {
    /// The application itself renders the audio, or its readable image is not
    /// in the verified re-output list.
    Original,
    /// A known virtual mixer re-outputs another application's audio into this
    /// session; capturing it would duplicate or reintroduce a copy.
    Reoutput,
    /// The image could not be read. The session may still be planned, but the
    /// plan is marked unconfirmed.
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
    /// re-output (`ExcludedReoutput`), noting a multi-session original process
    /// (`SharedProcess`), excluding an elevated process with unreadable
    /// creation time (`MissingCreationTime`), or having no non-excluded active
    /// audio yet (`NoPlannedAudio`) does not invalidate confirmed roots or
    /// live-refresh silence.
    pub fn blocking_notices(&self) -> impl Iterator<Item = PlanNotice> + '_ {
        self.notices.iter().copied().filter(|notice| {
            !matches!(
                notice,
                PlanNotice::ExcludedReoutput { .. }
                    | PlanNotice::SharedProcess { .. }
                    | PlanNotice::MissingCreationTime { .. }
                    | PlanNotice::NoPlannedAudio
            )
        })
    }

    /// The plan has at least one root and no boundary that needs a live
    /// diagnosis. A rejected re-output, a multi-session original app, or an
    /// excluded elevated process does not block the confirmed original roots.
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
    let mut excluded_roots: BTreeSet<u32> = reoutput_pids.clone();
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
            // An elevated/admin process cannot be verified for PID reuse by an
            // unelevated client; exclude it rather than guessing or blocking
            // other confirmed applications.
            notices.insert(PlanNotice::MissingCreationTime { pid: session.pid });
            excluded_roots.insert(session.pid);
            ignored.entry(session.pid).or_default().push(session);
            continue;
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

    // Ambiguity is a property of the whole captured subtree, including the
    // root itself: the root can serve two sessions or add system sounds.
    for root in &roots {
        for pid in tree.pids() {
            if tree.subtree_relation(*root, pid) != Ancestry::Descendant {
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
mod tests;
