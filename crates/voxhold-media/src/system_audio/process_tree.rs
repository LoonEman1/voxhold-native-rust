//! Pure process-tree model used by the monitor capture plan.
//!
//! The Windows snapshot is reduced to `pid -> parent` plus the image path. The
//! model never opens a process or an audio device, so the rules that decide
//! which process trees may be captured are testable on every platform.
//!
//! A malformed snapshot can contain a cycle or a missing parent. Every walk is
//! bounded and treats such a chain as "not an ancestor" instead of looping.

use std::collections::BTreeMap;

/// One process of a snapshot. `parent == 0` means the root of the snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessNode {
    pub pid: u32,
    pub parent: u32,
    pub image_path: Option<String>,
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

    pub fn image_path(&self, pid: u32) -> Option<&str> {
        self.nodes
            .get(&pid)
            .and_then(|node| node.image_path.as_deref())
    }

    /// Every process id of the snapshot, in ascending order.
    pub fn pids(&self) -> impl Iterator<Item = u32> + '_ {
        self.nodes.keys().copied()
    }

    /// Whether `pid` is below `ancestor` in this snapshot. A cycle, a missing
    /// parent or PID 0 ends the walk with `false`.
    pub fn is_descendant(&self, pid: u32, ancestor: u32) -> bool {
        if pid == 0 || ancestor == 0 || pid == ancestor {
            return false;
        }
        let mut current = self.parent(pid);
        for _ in 0..2048 {
            let Some(parent) = current else {
                return false;
            };
            if parent == ancestor {
                return true;
            }
            if parent == 0 || parent == pid {
                return false;
            }
            current = self.parent(parent);
        }
        false
    }

    /// Whether the process tree rooted at `root` contains `target`.
    pub fn subtree_contains(&self, root: u32, target: u32) -> bool {
        root != 0 && (root == target || self.is_descendant(target, root))
    }
}

/// Last path component of an image path, for a case-insensitive comparison of
/// two processes of the same build.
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
            image_path: Some(format!("C:\\Apps\\{pid}.exe")),
        }
    }

    #[test]
    fn a_parent_and_child_relation_is_directional() {
        let tree = ProcessTree::new([node(100, 0), node(150, 100), node(300, 0)]);
        assert!(tree.is_descendant(150, 100));
        assert!(!tree.is_descendant(100, 150));
        assert!(tree.subtree_contains(100, 150));
        assert!(!tree.subtree_contains(150, 100));
        assert_eq!(tree.parent(150), Some(100));
        assert_eq!(tree.image_path(150), Some("C:\\Apps\\150.exe"));
    }

    #[test]
    fn pid_zero_and_a_cycle_do_not_loop() {
        let tree = ProcessTree::new([node(0, 0), node(10, 11), node(11, 10)]);
        assert!(tree.node(0).is_none());
        assert!(!tree.is_descendant(10, 10));
        let _ = tree.is_descendant(10, 11);
        let _ = tree.is_descendant(11, 10);
        assert_eq!(tree.pids().collect::<Vec<_>>(), vec![10, 11]);
    }

    #[test]
    fn the_image_name_is_extracted_for_a_case_insensitive_comparison() {
        assert_eq!(image_name("C:\\Games\\Game.EXE"), "Game.EXE");
        assert_eq!(image_name("/usr/bin/app"), "app");
        assert_eq!(image_name("app.exe"), "app.exe");
        assert_eq!(image_name(""), "");
    }
}
