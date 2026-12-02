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
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use dicomfs_core::Blob;
use dicomfs_vfs::{Attr, Entry, Node};

/// Inode number of the root directory.
pub(crate) const ROOT: u64 = 1;

/// A value and the time the backend produced it.
#[derive(Debug, Clone)]
pub(crate) struct Seen<T> {
    pub(crate) at: Instant,
    pub(crate) value: T,
}

/// What the kernel can still hold of a file's content when the file is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pages {
    /// The kernel knows another size, or none: its size and cached pages are wrong.
    Stale,
    /// The kernel knows the size, but cached pages can hold other bytes.
    Sized,
    /// The previous open served the same buffer, so cached pages hold these bytes. The weak
    /// reference keeps the buffer's address from being reused while it is remembered.
    Kept,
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
    served: Weak<Vec<u8>>,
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
            served: Weak::new(),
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

    /// Records `data` as the content of an open of `ino` and returns what the kernel can still
    /// hold of the content.
    pub(crate) fn open(&mut self, ino: u64, data: &Blob) -> Pages {
        let Some(s) = self.slots.get_mut(&ino) else {
            return Pages::Stale;
        };
        let len = data.len() as u64;
        let served = Arc::downgrade(data);
        let pages = if s.size != Some(len) {
            Pages::Stale
        } else if Weak::ptr_eq(&s.served, &served) {
            Pages::Kept
        } else {
            Pages::Sized
        };
        s.size = Some(len);
        s.served = served;
        pages
    }

    /// Records a read of `data` through the page cache of `ino`. Pages of a buffer other than
    /// the last one served make all cached pages untrusted.
    pub(crate) fn read(&mut self, ino: u64, data: &Blob) {
        if let Some(s) = self.slots.get_mut(&ino)
            && !std::ptr::eq(s.served.as_ptr(), Arc::as_ptr(data))
        {
            s.served = Weak::new();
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

    /// The inode of directory `dir` and the listing last remembered for it, whatever its
    /// age, for hints only.
    pub(crate) fn remembered(&self, dir: &Node) -> Option<(u64, Arc<[Entry]>)> {
        let ino = *self.by_node.get(dir)?;
        let l = self.slots.get(&ino)?.listing.as_ref()?;
        Some((ino, Arc::clone(&l.value)))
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
    fn pages_are_kept_only_for_the_buffer_of_the_last_open() {
        let mut t = Inodes::new(10, TTL);
        let a = t.lookup(study(1));
        let first: Blob = Arc::new(vec![1, 2, 3]);
        assert_eq!(t.open(a, &first), Pages::Stale);
        assert_eq!(t.size(a), Some(3));
        assert_eq!(t.open(a, &first), Pages::Kept);
        let same_bytes: Blob = Arc::new(vec![1, 2, 3]);
        assert_eq!(t.open(a, &same_bytes), Pages::Sized);
        assert_eq!(t.open(a, &same_bytes), Pages::Kept);
        drop(first);
        let longer: Blob = Arc::new(vec![1, 2, 3, 4]);
        assert_eq!(t.open(a, &longer), Pages::Stale);
        t.set_size(a, 9);
        assert_eq!(t.open(a, &longer), Pages::Stale);
        let b = t.ino(study(2));
        assert_eq!(t.open(b, &longer), Pages::Stale);
        assert_eq!(t.open(999, &longer), Pages::Stale);
    }

    #[test]
    fn a_read_of_an_older_buffer_makes_cached_pages_untrusted() {
        let mut t = Inodes::new(10, TTL);
        let a = t.lookup(study(1));
        let old: Blob = Arc::new(vec![1, 2, 3]);
        let new: Blob = Arc::new(vec![4, 5, 6]);
        t.open(a, &old);
        assert_eq!(t.open(a, &new), Pages::Sized);
        t.read(a, &new);
        assert_eq!(t.open(a, &new), Pages::Kept);
        t.read(a, &old);
        assert_eq!(t.open(a, &new), Pages::Sized);
        t.read(999, &old);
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
        assert_eq!(
            t.remembered(&Node::Root).map(|(ino, _)| ino),
            Some(ROOT),
            "a hint outlives the validity"
        );
        assert!(t.remembered(&study(1)).is_none());
    }
}
