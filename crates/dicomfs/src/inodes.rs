//! Mapping between tree nodes and kernel inode numbers.
//!
//! Numbers grow monotonically and are never reused, so a stale kernel reference can never
//! reach a different node. A node the kernel holds (lookup count above zero) stays mapped.
//! Other mappings are idle and the least recently used ones go when there are too many.

use std::collections::{BTreeMap, HashMap};

use dicomfs_vfs::Node;

/// Inode number of the root directory.
pub(crate) const ROOT: u64 = 1;

#[derive(Debug)]
pub(crate) struct Inodes {
    by_node: HashMap<Node, u64>,
    slots: HashMap<u64, Slot>,
    idle: BTreeMap<u64, u64>,
    next: u64,
    tick: u64,
    max_idle: usize,
}

#[derive(Debug)]
struct Slot {
    node: Node,
    lookups: u64,
    size: Option<u64>,
    idle: Option<u64>,
}

impl Inodes {
    /// A table with only the root, keeping at most `max_idle` idle mappings.
    pub(crate) fn new(max_idle: usize) -> Self {
        let root = Slot {
            node: Node::Root,
            lookups: 0,
            size: None,
            idle: None,
        };
        Self {
            by_node: HashMap::from([(Node::Root, ROOT)]),
            slots: HashMap::from([(ROOT, root)]),
            idle: BTreeMap::new(),
            next: ROOT + 1,
            tick: 0,
            max_idle,
        }
    }

    pub(crate) fn node(&self, ino: u64) -> Option<&Node> {
        self.slots.get(&ino).map(|s| &s.node)
    }

    /// The content size learned for this inode, if any.
    pub(crate) fn size(&self, ino: u64) -> Option<u64> {
        self.slots.get(&ino).and_then(|s| s.size)
    }

    pub(crate) fn set_size(&mut self, ino: u64, size: u64) {
        if let Some(s) = self.slots.get_mut(&ino) {
            s.size = Some(size);
        }
    }

    /// The inode the kernel now holds one more reference to.
    pub(crate) fn lookup(&mut self, node: Node) -> u64 {
        let ino = self.ino(node);
        if let Some(s) = self.slots.get_mut(&ino) {
            s.lookups += 1;
            if let Some(t) = s.idle.take() {
                self.idle.remove(&t);
            }
        }
        ino
    }

    /// The inode of a node, without a kernel reference (as `readdir` reports it).
    pub(crate) fn ino(&mut self, node: Node) -> u64 {
        if let Some(&ino) = self.by_node.get(&node) {
            self.touch(ino);
            return ino;
        }
        let ino = self.next;
        self.next += 1;
        self.by_node.insert(node.clone(), ino);
        self.slots.insert(
            ino,
            Slot {
                node,
                lookups: 0,
                size: None,
                idle: None,
            },
        );
        self.touch(ino);
        self.prune();
        ino
    }

    /// Drops `n` kernel references.
    pub(crate) fn forget(&mut self, ino: u64, n: u64) {
        if let Some(s) = self.slots.get_mut(&ino) {
            s.lookups = s.lookups.saturating_sub(n);
            self.touch(ino);
            self.prune();
        }
    }

    fn touch(&mut self, ino: u64) {
        if ino == ROOT {
            return;
        }
        let Some(s) = self.slots.get_mut(&ino) else {
            return;
        };
        if s.lookups > 0 {
            return;
        }
        if let Some(t) = s.idle.take() {
            self.idle.remove(&t);
        }
        self.tick += 1;
        s.idle = Some(self.tick);
        self.idle.insert(self.tick, ino);
    }

    fn prune(&mut self) {
        while self.idle.len() > self.max_idle {
            let Some((_, ino)) = self.idle.pop_first() else {
                return;
            };
            if let Some(s) = self.slots.remove(&ino) {
                self.by_node.remove(&s.node);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use dicomfs_core::Uid;

    use super::*;

    fn study(n: u32) -> Node {
        let uid = Uid::parse(&format!("2.25.{n}")).expect("valid UID");
        Node::Study(dicomfs_vfs::Anchor::Uid, uid)
    }

    #[test]
    fn a_node_keeps_its_number() {
        let mut t = Inodes::new(10);
        let a = t.ino(study(1));
        assert_eq!(t.lookup(study(1)), a);
        assert_ne!(t.ino(study(2)), a);
        assert_eq!(t.node(a), Some(&study(1)));
        assert_eq!(t.lookup(Node::Root), ROOT);
    }

    #[test]
    fn referenced_nodes_survive_pruning() {
        let mut t = Inodes::new(1);
        let held = t.lookup(study(1));
        for n in 2..10 {
            t.ino(study(n));
        }
        assert_eq!(t.node(held), Some(&study(1)));
        assert_eq!(t.node(ROOT), Some(&Node::Root));
        assert_eq!(t.slots.len(), 3);
    }

    #[test]
    fn forgotten_nodes_are_pruned_and_numbers_are_not_reused() {
        let mut t = Inodes::new(1);
        let first = t.lookup(study(1));
        t.lookup(study(1));
        t.forget(first, 1);
        t.ino(study(2));
        assert_eq!(t.node(first), Some(&study(1)));
        t.forget(first, 1);
        t.ino(study(3));
        assert_eq!(t.node(first), None);
        let again = t.lookup(study(1));
        assert!(again > first);
    }

    #[test]
    fn the_least_recently_used_idle_node_goes_first() {
        let mut t = Inodes::new(2);
        let a = t.ino(study(1));
        let b = t.ino(study(2));
        t.ino(study(1));
        t.ino(study(3));
        assert_eq!(t.node(a), Some(&study(1)));
        assert_eq!(t.node(b), None);
    }

    #[test]
    fn sizes_belong_to_their_inode() {
        let mut t = Inodes::new(10);
        let a = t.lookup(study(1));
        assert_eq!(t.size(a), None);
        t.set_size(a, 42);
        assert_eq!(t.size(a), Some(42));
        let b = t.ino(study(2));
        assert_eq!(t.size(b), None);
    }
}
