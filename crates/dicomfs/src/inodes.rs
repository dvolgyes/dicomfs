//! Per-inode state: the mapping between tree nodes and kernel inode numbers, and what the
//! adapter has learned about each inode.
//!
//! Numbers grow monotonically and are never reused, so a stale kernel reference can never
//! reach a different node. A node the kernel holds (lookup count above zero) stays mapped.
//! Other mappings are idle and the least recently used ones go when there are too many.
//!
//! Attributes and directory listings are remembered for the kernel TTL from the moment the
//! backend answered, the same bound the kernel's own caches have. They let `lookup` and
//! `getattr` answer without the backend, also for files whose kernel TTL is zero.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use dicomfs_vfs::{Attr, Entry, Node};

/// Inode number of the root directory.
pub(crate) const ROOT: u64 = 1;

/// A value and the time the backend produced it.
#[derive(Debug, Clone)]
pub(crate) struct Seen<T> {
    pub(crate) at: Instant,
    pub(crate) value: T,
}

#[derive(Debug)]
pub(crate) struct Inodes {
    by_node: HashMap<Node, u64>,
    slots: HashMap<u64, Slot>,
    idle: BTreeMap<u64, u64>,
    next: u64,
    tick: u64,
    max_idle: usize,
    ttl: Duration,
}

#[derive(Debug)]
struct Slot {
    node: Node,
    lookups: u64,
    size: Option<u64>,
    attr: Option<Seen<Attr>>,
    listing: Option<Seen<Arc<[Entry]>>>,
    idle: Option<u64>,
}

impl Slot {
    fn new(node: Node) -> Self {
        Self {
            node,
            lookups: 0,
            size: None,
            attr: None,
            listing: None,
            idle: None,
        }
    }
}

impl Inodes {
    /// A table with only the root, keeping at most `max_idle` idle mappings and remembering
    /// backend answers for `ttl`.
    pub(crate) fn new(max_idle: usize, ttl: Duration) -> Self {
        Self {
            by_node: HashMap::from([(Node::Root, ROOT)]),
            slots: HashMap::from([(ROOT, Slot::new(Node::Root))]),
            idle: BTreeMap::new(),
            next: ROOT + 1,
            tick: 0,
            max_idle,
            ttl,
        }
    }

    pub(crate) fn node(&self, ino: u64) -> Option<&Node> {
        self.slots.get(&ino).map(|s| &s.node)
    }

    /// The content size learned for this inode, if any. It does not expire.
    pub(crate) fn size(&self, ino: u64) -> Option<u64> {
        self.slots.get(&ino).and_then(|s| s.size)
    }

    pub(crate) fn set_size(&mut self, ino: u64, size: u64) {
        if let Some(s) = self.slots.get_mut(&ino) {
            s.size = Some(size);
        }
    }

    /// Remembers attributes the backend produced at `at`, unless newer ones are known.
    pub(crate) fn set_attr(&mut self, ino: u64, attr: &Attr, at: Instant) {
        let Some(s) = self.slots.get_mut(&ino) else {
            return;
        };
        if s.attr.as_ref().is_some_and(|a| a.at > at) {
            return;
        }
        if let Some(n) = attr.size {
            s.size = Some(n);
        }
        s.attr = Some(Seen { at, value: *attr });
    }

    /// The remembered attributes, while they are valid at `now`.
    pub(crate) fn attr(&self, ino: u64, now: Instant) -> Option<Seen<Attr>> {
        let a = self.slots.get(&ino)?.attr.as_ref()?;
        self.left(a.at, now)?;
        Some(a.clone())
    }

    pub(crate) fn set_listing(&mut self, ino: u64, listing: Seen<Arc<[Entry]>>) {
        if let Some(s) = self.slots.get_mut(&ino) {
            s.listing = Some(listing);
        }
    }

    /// The remembered listing of a directory, while it is valid at `now`.
    pub(crate) fn listing(&self, ino: u64, now: Instant) -> Option<Seen<Arc<[Entry]>>> {
        let l = self.slots.get(&ino)?.listing.as_ref()?;
        self.left(l.at, now)?;
        Some(l.clone())
    }

    /// Remaining validity of a backend answer from `at`; `None` once it has expired.
    pub(crate) fn left(&self, at: Instant, now: Instant) -> Option<Duration> {
        let left = self.ttl.checked_sub(now.saturating_duration_since(at))?;
        (!left.is_zero()).then_some(left)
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
        self.slots.insert(ino, Slot::new(node));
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
    use std::time::SystemTime;

    use dicomfs_core::Uid;
    use dicomfs_vfs::Kind;

    use super::*;

    const TTL: Duration = Duration::from_secs(10);

    fn study(n: u32) -> Node {
        let uid = Uid::parse(&format!("2.25.{n}")).expect("valid UID");
        Node::Study(dicomfs_vfs::Anchor::Uid, uid)
    }

    fn file(size: Option<u64>) -> Attr {
        Attr {
            kind: Kind::File,
            size,
            time: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn a_node_keeps_its_number() {
        let mut t = Inodes::new(10, TTL);
        let a = t.ino(study(1));
        assert_eq!(t.lookup(study(1)), a);
        assert_ne!(t.ino(study(2)), a);
        assert_eq!(t.node(a), Some(&study(1)));
        assert_eq!(t.lookup(Node::Root), ROOT);
    }

    #[test]
    fn referenced_nodes_survive_pruning() {
        let mut t = Inodes::new(1, TTL);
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
        let mut t = Inodes::new(1, TTL);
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
        let mut t = Inodes::new(2, TTL);
        let a = t.ino(study(1));
        let b = t.ino(study(2));
        t.ino(study(1));
        t.ino(study(3));
        assert_eq!(t.node(a), Some(&study(1)));
        assert_eq!(t.node(b), None);
    }

    #[test]
    fn sizes_belong_to_their_inode() {
        let mut t = Inodes::new(10, TTL);
        let a = t.lookup(study(1));
        assert_eq!(t.size(a), None);
        t.set_size(a, 42);
        assert_eq!(t.size(a), Some(42));
        let b = t.ino(study(2));
        assert_eq!(t.size(b), None);
    }

    #[test]
    fn attributes_expire_with_the_age_of_the_answer() {
        let mut t = Inodes::new(10, TTL);
        let a = t.lookup(study(1));
        let at = Instant::now();
        t.set_attr(a, &file(None), at);
        let now = at + Duration::from_secs(4);
        let seen = t.attr(a, now).expect("fresh");
        assert_eq!(t.left(seen.at, now), Some(Duration::from_secs(6)));
        assert!(t.attr(a, at + TTL).is_none());
        t.set_attr(a, &file(None), at + Duration::from_secs(1));
        t.set_attr(a, &file(None), at);
        assert!(
            t.attr(a, at + TTL).is_some(),
            "an older answer replaced a newer one"
        );
    }

    #[test]
    fn a_learned_size_outlives_attributes_without_one() {
        let mut t = Inodes::new(10, TTL);
        let a = t.lookup(study(1));
        let at = Instant::now();
        t.set_attr(a, &file(Some(7)), at);
        t.set_attr(a, &file(None), at + Duration::from_secs(1));
        assert_eq!(t.size(a), Some(7));
    }

    #[test]
    fn listings_expire_with_the_age_of_the_answer() {
        let mut t = Inodes::new(10, TTL);
        let at = Instant::now();
        let value: Arc<[Entry]> = Arc::from(Vec::new());
        t.set_listing(ROOT, Seen { at, value });
        assert!(t.listing(ROOT, at + Duration::from_secs(9)).is_some());
        assert!(t.listing(ROOT, at + TTL).is_none());
    }
}
