//! Pure process-tree model used by the monitor capture plan.
//!
//! The Windows snapshot is reduced to `pid -> parent` plus a redacted image
//! name and a process creation time. The model never opens a process or an
//! audio device, so the rules that decide which process trees may be captured
//! are testable on every platform.
//!
//! A PID is not an identity: Windows reuses it after the process exits. The
//! creation time from `GetProcessTimes` is stored next to the PID and is
//! revalidated when a capture opens; see [`ProcessIdentity`].
//!
//! A malformed snapshot can contain a cycle or a missing parent. Every walk is
//! bounded by [`MAX_ANCESTRY_DEPTH`], keeps a visited set and reports
//! [`Ancestry::Unknown`] instead of silently treating the chain as unrelated.

use std::collections::{BTreeMap, BTreeSet};

/// The longest parent walk a snapshot may need. Real Windows trees are much
/// shallower; the bound only stops a malformed snapshot from looping.
pub const MAX_ANCESTRY_DEPTH: usize = 1024;

/// One process of a snapshot. `parent == 0` means the root of the snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessNode {
    pub pid: u32,
    pub parent: u32,
    /// Redacted file name of the process image (the last path component).
    /// Never a full path: Windows installs applications under user profiles,
    /// so a full path is personal data. The Windows adapter calls
    /// [`image_name`] before storing it here.
    pub image_name: Option<String>,
    /// `FILETIME` creation time from `GetProcessTimes`, combined into one
    /// `u64`. Together with `pid` it is the stable process identity.
    pub creation_time: Option<u64>,
}

impl ProcessNode {
    /// The identity that a capture revalidates before it starts reading audio.
    pub fn identity(&self) -> ProcessIdentity {
        ProcessIdentity {
            pid: self.pid,
            creation_time: self.creation_time,
        }
    }
}

/// Stable identity of one process. PID reuse makes a bare `pid` unsafe for a
/// capture that spans seconds: a new process can inherit the old number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub creation_time: Option<u64>,
}

/// Result of walking parents from `pid` towards `ancestor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ancestry {
    /// `ancestor` is a proper ancestor of `pid`.
    Descendant,
    /// The walk reached PID 0 or the end of a complete chain without a match.
    Unrelated,
    /// A parent is missing from the snapshot, a cycle was found or the depth
    /// bound was hit. The relation must not be treated as unrelated.
    Unknown,
}

/// The process relation of one snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessTree {
    nodes: BTreeMap<u32, ProcessNode>,
}

impl ProcessTree {
    /// Build a tree from a snapshot. PID 0 is the system idle process, never a
    /// capture target, and is not stored.
    pub fn new(nodes: impl IntoIterator<Item = ProcessNode>) -> Self {
        Self {
            nodes: nodes
                .into_iter()
                .filter(|node| node.pid != 0)
                .map(|node| (node.pid, node))
                .collect(),
        }
    }

    pub fn node(&self, pid: u32) -> Option<&ProcessNode> {
        self.nodes.get(&pid)
    }

    pub fn parent(&self, pid: u32) -> Option<u32> {
        self.nodes.get(&pid).map(|node| node.parent)
    }

    pub fn image_name(&self, pid: u32) -> Option<&str> {
        self.nodes
            .get(&pid)
            .and_then(|node| node.image_name.as_deref())
    }

    /// Every process id of the snapshot, in ascending order.
    pub fn pids(&self) -> impl Iterator<Item = u32> + '_ {
        self.nodes.keys().copied()
    }

    /// Whether `pid` is a proper descendant of `ancestor`.
    ///
    /// On Windows, processes are not reparented when their parent exits (for
    /// example, Explorer's `userinit.exe` exits right after login), and an
    /// exited parent's PID can later be reused by a younger process. Walking
    /// into an exited parent or a younger process stops the chain cleanly as
    /// `Descendant` (if `ancestor` was already seen) or `Unrelated`. A missing
    /// target `pid`, a cycle or hitting [`MAX_ANCESTRY_DEPTH`] still returns
    /// [`Ancestry::Unknown`].
    pub fn ancestry(&self, pid: u32, ancestor: u32) -> Ancestry {
        if pid == 0 || ancestor == 0 || pid == ancestor {
            return Ancestry::Unrelated;
        }
        if !self.nodes.contains_key(&pid) {
            return Ancestry::Unknown;
        }

        let mut visited = BTreeSet::new();
        visited.insert(pid);
        let mut current = pid;
        let mut found = false;
        for _ in 0..MAX_ANCESTRY_DEPTH {
            let Some(node) = self.nodes.get(&current) else {
                return if found {
                    Ancestry::Descendant
                } else {
                    Ancestry::Unrelated
                };
            };
            let parent = node.parent;
            if parent == 0 {
                return if found {
                    Ancestry::Descendant
                } else {
                    Ancestry::Unrelated
                };
            }
            let Some(parent_node) = self.nodes.get(&parent) else {
                if parent == ancestor {
                    found = true;
                }
                return if found {
                    Ancestry::Descendant
                } else {
                    Ancestry::Unrelated
                };
            };
            if let (Some(child_created), Some(parent_created)) =
                (node.creation_time, parent_node.creation_time)
            {
                if parent_created > child_created {
                    // The original parent exited and its PID was reused by a
                    // younger process. Stop walking before treating it as an
                    // ancestor or a false cycle.
                    return if found {
                        Ancestry::Descendant
                    } else {
                        Ancestry::Unrelated
                    };
                }
            }
            if !visited.insert(parent) {
                return Ancestry::Unknown;
            }
            if parent == ancestor {
                found = true;
            }
            current = parent;
        }
        Ancestry::Unknown
    }

    /// Whether `target` is inside the subtree rooted at `root`, including the
    /// root itself. A missing root or target and a malformed chain are
    /// [`Ancestry::Unknown`]; a root equal to the target is always inside.
    pub fn subtree_relation(&self, root: u32, target: u32) -> Ancestry {
        if root == target {
            return Ancestry::Descendant;
        }
        if root == 0 || target == 0 {
            return Ancestry::Unrelated;
        }
        if !self.nodes.contains_key(&root) || !self.nodes.contains_key(&target) {
            return Ancestry::Unknown;
        }
        self.ancestry(target, root)
    }
}

/// Last path component of an image path. The session and process snapshots
/// store only this redacted name, never the full path with a user profile.
pub fn image_name(path: &str) -> &str {
    path.rsplit(['\\', '/'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(pid: u32, parent: u32) -> ProcessNode {
        ProcessNode {
            pid,
            parent,
            image_name: Some(format!("{pid}.exe")),
            creation_time: Some(1_000 + u64::from(pid)),
        }
    }

    #[test]
    fn a_parent_and_child_relation_is_directional() {
        let tree = ProcessTree::new([node(100, 0), node(150, 100), node(300, 0)]);
        assert_eq!(tree.ancestry(150, 100), Ancestry::Descendant);
        assert_eq!(tree.ancestry(100, 150), Ancestry::Unrelated);
        assert_eq!(tree.subtree_relation(100, 150), Ancestry::Descendant);
        assert_eq!(tree.subtree_relation(150, 100), Ancestry::Unrelated);
        assert_eq!(tree.subtree_relation(100, 100), Ancestry::Descendant);
        assert_eq!(tree.parent(150), Some(100));
        assert_eq!(tree.image_name(150), Some("150.exe"));
        assert_eq!(
            tree.node(150).map(ProcessNode::identity),
            Some(ProcessIdentity {
                pid: 150,
                creation_time: Some(1_150),
            })
        );
    }

    #[test]
    fn an_exited_parent_terminates_the_walk_while_missing_targets_stay_unknown() {
        let tree = ProcessTree::new([node(150, 999), node(200, 150)]);
        // Exited launcher/userinit (999) above live Windows processes is normal.
        assert_eq!(tree.ancestry(150, 100), Ancestry::Unrelated);
        assert_eq!(tree.ancestry(200, 150), Ancestry::Descendant);
        assert_eq!(tree.ancestry(150, 999), Ancestry::Descendant);
        // A missing target or root itself is still Unknown.
        assert_eq!(tree.subtree_relation(100, 150), Ancestry::Unknown);
        assert_eq!(tree.ancestry(999, 150), Ancestry::Unknown);
    }

    #[test]
    fn a_cycle_is_unknown_and_does_not_loop() {
        let mut a = node(10, 11);
        a.creation_time = Some(1_000);
        let mut b = node(11, 10);
        b.creation_time = Some(1_000);
        let tree = ProcessTree::new([a, b]);
        assert_eq!(tree.ancestry(10, 11), Ancestry::Unknown);
        assert_eq!(tree.ancestry(11, 10), Ancestry::Unknown);
        assert_eq!(tree.subtree_relation(10, 11), Ancestry::Unknown);
        assert_eq!(tree.subtree_relation(11, 10), Ancestry::Unknown);
        assert_eq!(tree.pids().collect::<Vec<_>>(), vec![10, 11]);
    }

    #[test]
    fn a_reused_younger_parent_pid_stops_the_walk_without_a_false_cycle() {
        // Process 10 (created at 100) was spawned by an exited parent whose PID
        // 11 was later reused by a child of 10 (created at 200).
        let old = ProcessNode {
            pid: 10,
            parent: 11,
            image_name: Some("launcher.exe".into()),
            creation_time: Some(100),
        };
        let younger_reused = ProcessNode {
            pid: 11,
            parent: 10,
            image_name: Some("child.exe".into()),
            creation_time: Some(200),
        };
        let unrelated_younger = ProcessNode {
            pid: 20,
            parent: 0,
            image_name: Some("other.exe".into()),
            creation_time: Some(300),
        };
        let tree = ProcessTree::new([old, younger_reused, unrelated_younger]);
        assert_eq!(tree.ancestry(11, 10), Ancestry::Descendant);
        assert_eq!(tree.ancestry(10, 11), Ancestry::Unrelated);
        assert_eq!(tree.ancestry(10, 20), Ancestry::Unrelated);
    }

    #[test]
    fn pid_zero_is_not_stored_and_a_parent_of_zero_ends_the_walk() {
        let tree = ProcessTree::new([node(0, 0), node(100, 0), node(150, 100)]);
        assert!(tree.node(0).is_none());
        assert_eq!(tree.ancestry(150, 0), Ancestry::Unrelated);
        assert_eq!(tree.subtree_relation(100, 150), Ancestry::Descendant);
        assert_eq!(tree.pids().collect::<Vec<_>>(), vec![100, 150]);
    }

    #[test]
    fn a_chain_longer_than_the_bound_is_unknown() {
        let nodes = (1..=(MAX_ANCESTRY_DEPTH as u32 + 2))
            .map(|pid| node(pid, pid - 1))
            .collect::<Vec<_>>();
        let tree = ProcessTree::new(nodes);
        assert_eq!(
            tree.ancestry(MAX_ANCESTRY_DEPTH as u32 + 2, 1),
            Ancestry::Unknown
        );
    }

    #[test]
    fn the_image_name_is_extracted_for_a_case_insensitive_comparison() {
        assert_eq!(image_name("C:\\Games\\Game.EXE"), "Game.EXE");
        assert_eq!(
            image_name("C:\\Users\\alice\\AppData\\Local\\app.exe"),
            "app.exe"
        );
        assert_eq!(image_name("/usr/bin/app"), "app");
        assert_eq!(image_name("app.exe"), "app.exe");
        assert_eq!(image_name(""), "");
    }
}
