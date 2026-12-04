//! The `upload/` namespace: virtual directories and the files stored through them.
//!
//! Entries live in memory only. A file entry holds the identity of the instance it stored,
//! never its bytes. Entries have stable ids, so a rename does not change the id of anything.

use std::{
    collections::{BTreeMap, HashMap},
    time::SystemTime,
};

use crate::domain::InstanceKey;

/// Stable identity of an entry. Ids are never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id(u64);

impl Id {
    /// The `upload/` directory itself.
    pub const ROOT: Self = Self(0);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("no such entry")]
    NotFound,
    #[error("entry exists")]
    Exists,
    #[error("not a directory")]
    NotDir,
    #[error("is a directory")]
    IsDir,
    #[error("directory not empty")]
    NotEmpty,
    #[error("invalid name or move")]
    Invalid,
    #[error("outside upload/")]
    ReadOnly,
    #[error("move between upload/ and another view")]
    CrossView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub parent: Id,
    pub name: String,
    /// Creation time.
    pub time: SystemTime,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Dir(BTreeMap<String, Id>),
    File(File),
}

/// Store state of a file entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct File {
    /// Increases with every change of the content.
    pub generation: u64,
    /// The instance of the last successful store, and its time.
    pub stored: Option<(InstanceKey, SystemTime)>,
    /// Changed since the last store started.
    pub dirty: bool,
    /// The last store failed and no change followed it.
    pub failed: bool,
}

/// The tree of `upload/`.
#[derive(Debug, Clone)]
pub struct Uploads {
    entries: HashMap<Id, Entry>,
    next: u64,
}

impl Uploads {
    pub fn new(now: SystemTime) -> Self {
        let root = Entry {
            parent: Id::ROOT,
            name: String::new(),
            time: now,
            kind: Kind::Dir(BTreeMap::new()),
        };
        Self {
            entries: HashMap::from([(Id::ROOT, root)]),
            next: 1,
        }
    }

    pub fn get(&self, id: Id) -> Option<&Entry> {
        self.entries.get(&id)
    }

    /// The directory that holds `id`; `None` for the root and for removed entries.
    pub fn parent(&self, id: Id) -> Option<Id> {
        if id == Id::ROOT {
            return None;
        }
        self.get(id).map(|e| e.parent)
    }

    pub fn lookup(&self, dir: Id, name: &str) -> Result<Id, Error> {
        self.dir(dir)?.get(name).copied().ok_or(Error::NotFound)
    }

    /// The entries of a directory, by name.
    pub fn children(&self, dir: Id) -> Result<Vec<(&str, Id)>, Error> {
        Ok(self
            .dir(dir)?
            .iter()
            .map(|(n, id)| (n.as_str(), *id))
            .collect())
    }

    pub fn mkdir(&mut self, dir: Id, name: &str, now: SystemTime) -> Result<Id, Error> {
        self.add(dir, name, now, Kind::Dir(BTreeMap::new()))
    }

    /// Adds an empty file entry that has not been stored.
    pub fn create(&mut self, dir: Id, name: &str, now: SystemTime) -> Result<Id, Error> {
        self.add(dir, name, now, Kind::File(File::default()))
    }

    /// Removes a file entry and returns its id.
    pub fn unlink(&mut self, dir: Id, name: &str) -> Result<Id, Error> {
        let id = self.lookup(dir, name)?;
        if self.is_dir(id) {
            return Err(Error::IsDir);
        }
        self.detach(id);
        Ok(id)
    }

    /// Removes an empty directory entry and returns its id.
    pub fn rmdir(&mut self, dir: Id, name: &str) -> Result<Id, Error> {
        let id = self.lookup(dir, name)?;
        match &self.entries[&id].kind {
            Kind::File(_) => return Err(Error::NotDir),
            Kind::Dir(c) if !c.is_empty() => return Err(Error::NotEmpty),
            Kind::Dir(_) => {}
        }
        self.detach(id);
        Ok(id)
    }

    /// Removes a file entry by id, wherever it is. Returns whether it was present.
    pub fn remove(&mut self, id: Id) -> bool {
        let file = self
            .entries
            .get(&id)
            .is_some_and(|e| matches!(e.kind, Kind::File(_)));
        if file {
            self.detach(id);
        }
        file
    }

    /// Moves an entry, as `rename(2)` does, and returns the id of the entry it replaced.
    ///
    /// A file replaces a file; a directory replaces an empty directory. With `noreplace`,
    /// an existing target fails with [`Error::Exists`]. A directory cannot move into itself.
    pub fn rename(
        &mut self,
        dir: Id,
        name: &str,
        to: Id,
        to_name: &str,
        noreplace: bool,
    ) -> Result<Option<Id>, Error> {
        let id = self.lookup(dir, name)?;
        valid(to_name)?;
        let target = match self.dir(to)?.get(to_name) {
            Some(&t) if t == id => return Ok(None),
            Some(_) if noreplace => return Err(Error::Exists),
            other => other.copied(),
        };
        if self.is_dir(id) && self.within(to, id) {
            return Err(Error::Invalid);
        }
        if let Some(t) = target {
            match (&self.entries[&id].kind, &self.entries[&t].kind) {
                (Kind::File(_), Kind::Dir(_)) => return Err(Error::IsDir),
                (Kind::Dir(_), Kind::File(_)) => return Err(Error::NotDir),
                (Kind::Dir(_), Kind::Dir(c)) if !c.is_empty() => return Err(Error::NotEmpty),
                _ => {}
            }
            self.detach(t);
        }
        self.unlink_name(id);
        let e = self.entries.get_mut(&id).ok_or(Error::NotFound)?;
        e.parent = to;
        to_name.clone_into(&mut e.name);
        self.dir_mut(to)?.insert(to_name.to_owned(), id);
        Ok(target)
    }

    /// Records a change of the content: the file is dirty and no longer failed.
    pub fn change(&mut self, id: Id) -> Result<(), Error> {
        let f = self.file(id)?;
        f.generation += 1;
        f.dirty = true;
        f.failed = false;
        Ok(())
    }

    /// Starts a store of the current content and returns its generation.
    pub fn begin(&mut self, id: Id) -> Result<u64, Error> {
        let f = self.file(id)?;
        f.dirty = false;
        Ok(f.generation)
    }

    /// Records a successful store of `generation`. Returns `false`, and changes nothing, if the
    /// entry is gone or its content changed since.
    pub fn stored(&mut self, id: Id, generation: u64, key: InstanceKey, now: SystemTime) -> bool {
        self.settle(id, generation, |f| {
            f.stored = Some((key, now));
            f.failed = false;
        })
    }

    /// Records a failed store of `generation`, with the same conditions as [`Self::stored`].
    pub fn failed(&mut self, id: Id, generation: u64) -> bool {
        self.settle(id, generation, |f| f.failed = true)
    }

    fn settle(&mut self, id: Id, generation: u64, apply: impl FnOnce(&mut File)) -> bool {
        match self.file(id) {
            Ok(f) if f.generation == generation => {
                apply(f);
                true
            }
            _ => false,
        }
    }

    fn add(&mut self, dir: Id, name: &str, time: SystemTime, kind: Kind) -> Result<Id, Error> {
        valid(name)?;
        if self.dir(dir)?.contains_key(name) {
            return Err(Error::Exists);
        }
        let id = Id(self.next);
        self.next += 1;
        self.dir_mut(dir)?.insert(name.to_owned(), id);
        let name = name.to_owned();
        self.entries.insert(
            id,
            Entry {
                parent: dir,
                name,
                time,
                kind,
            },
        );
        Ok(id)
    }

    fn detach(&mut self, id: Id) {
        self.unlink_name(id);
        self.entries.remove(&id);
    }

    fn unlink_name(&mut self, id: Id) {
        let Some(e) = self.entries.get(&id) else {
            return;
        };
        let (parent, name) = (e.parent, e.name.clone());
        if let Ok(c) = self.dir_mut(parent) {
            c.remove(&name);
        }
    }

    /// Whether `id` is `ancestor` or lies below it.
    fn within(&self, mut id: Id, ancestor: Id) -> bool {
        loop {
            if id == ancestor {
                return true;
            }
            match self.parent(id) {
                Some(p) => id = p,
                None => return false,
            }
        }
    }

    fn is_dir(&self, id: Id) -> bool {
        self.entries
            .get(&id)
            .is_some_and(|e| matches!(e.kind, Kind::Dir(_)))
    }

    fn dir(&self, id: Id) -> Result<&BTreeMap<String, Id>, Error> {
        match &self.entries.get(&id).ok_or(Error::NotFound)?.kind {
            Kind::Dir(c) => Ok(c),
            Kind::File(_) => Err(Error::NotDir),
        }
    }

    fn dir_mut(&mut self, id: Id) -> Result<&mut BTreeMap<String, Id>, Error> {
        match &mut self.entries.get_mut(&id).ok_or(Error::NotFound)?.kind {
            Kind::Dir(c) => Ok(c),
            Kind::File(_) => Err(Error::NotDir),
        }
    }

    fn file(&mut self, id: Id) -> Result<&mut File, Error> {
        match &mut self.entries.get_mut(&id).ok_or(Error::NotFound)?.kind {
            Kind::File(f) => Ok(f),
            Kind::Dir(_) => Err(Error::IsDir),
        }
    }
}

/// Checks a single path component: not empty, not `.` or `..`, no `/` or NUL, ≤ 255 bytes.
fn valid(name: &str) -> Result<(), Error> {
    let ok = !matches!(name, "" | "." | "..") && name.len() <= 255 && !name.contains(['/', '\0']);
    if ok { Ok(()) } else { Err(Error::Invalid) }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::domain::Uid;
    use proptest::{prelude::*, sample::select};

    use super::*;

    fn t(s: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(s)
    }

    fn key(n: &str) -> InstanceKey {
        let uid = |s: &str| Uid::parse(s).expect("UID");
        InstanceKey {
            study: uid("1.2"),
            series: uid("1.2.3"),
            instance: uid(n),
        }
    }

    fn names(u: &Uploads, dir: Id) -> Vec<String> {
        u.children(dir)
            .expect("directory")
            .into_iter()
            .map(|(n, _)| n.to_owned())
            .collect()
    }

    #[test]
    fn nested_directories_and_files_are_listed_by_name() {
        let mut u = Uploads::new(t(0));
        let a = u.mkdir(Id::ROOT, "a", t(1)).expect("mkdir");
        let b = u.mkdir(a, "b", t(2)).expect("mkdir");
        let f = u.create(b, "1.dcm", t(3)).expect("create");
        u.create(a, "z.dcm", t(4)).expect("create");

        assert_eq!(names(&u, a), ["b", "z.dcm"]);
        assert_eq!(u.lookup(b, "1.dcm"), Ok(f));
        assert_eq!(u.parent(f), Some(b));
        assert_eq!(u.parent(Id::ROOT), None);
        assert_eq!(u.get(b).map(|e| e.time), Some(t(2)));
        assert_eq!(u.mkdir(a, "b", t(5)), Err(Error::Exists));
        assert_eq!(u.create(a, "b", t(5)), Err(Error::Exists));
        assert_eq!(u.create(f, "x", t(5)), Err(Error::NotDir));
        assert_eq!(u.lookup(a, "missing"), Err(Error::NotFound));
    }

    #[test]
    fn invalid_names_are_refused() {
        let mut u = Uploads::new(t(0));
        let long = "x".repeat(256);
        for name in ["", ".", "..", "a/b", "a\0b", long.as_str()] {
            assert_eq!(
                u.mkdir(Id::ROOT, name, t(1)),
                Err(Error::Invalid),
                "{name:?}"
            );
            assert_eq!(
                u.create(Id::ROOT, name, t(1)),
                Err(Error::Invalid),
                "{name:?}"
            );
        }
        u.create(Id::ROOT, &"x".repeat(255), t(1))
            .expect("255 bytes");
        let f = u.create(Id::ROOT, "f", t(1)).expect("create");
        assert_eq!(
            u.rename(Id::ROOT, "f", Id::ROOT, "..", false),
            Err(Error::Invalid)
        );
        assert_eq!(u.lookup(Id::ROOT, "f"), Ok(f));
    }

    #[test]
    fn unlink_takes_files_and_rmdir_takes_empty_directories() {
        let mut u = Uploads::new(t(0));
        let d = u.mkdir(Id::ROOT, "d", t(1)).expect("mkdir");
        let f = u.create(d, "f", t(1)).expect("create");

        assert_eq!(u.unlink(Id::ROOT, "d"), Err(Error::IsDir));
        assert_eq!(u.rmdir(d, "f"), Err(Error::NotDir));
        assert_eq!(u.rmdir(Id::ROOT, "d"), Err(Error::NotEmpty));
        assert_eq!(u.unlink(d, "f"), Ok(f));
        assert_eq!(u.get(f), None);
        assert_eq!(u.rmdir(Id::ROOT, "d"), Ok(d));
        assert_eq!(names(&u, Id::ROOT), Vec::<String>::new());
    }

    #[test]
    fn rename_keeps_ids_and_moves_whole_subtrees() {
        let mut u = Uploads::new(t(0));
        let a = u.mkdir(Id::ROOT, "a", t(1)).expect("mkdir");
        let f = u.create(a, "1.dcm", t(1)).expect("create");
        let c = u.mkdir(Id::ROOT, "c", t(1)).expect("mkdir");

        assert_eq!(u.rename(Id::ROOT, "a", c, "b", false), Ok(None));
        assert_eq!(u.lookup(c, "b"), Ok(a));
        assert_eq!(u.lookup(a, "1.dcm"), Ok(f));
        assert_eq!(u.parent(a), Some(c));
        assert_eq!(u.lookup(Id::ROOT, "a"), Err(Error::NotFound));
        assert_eq!(
            u.rename(c, "b", c, "b", true),
            Ok(None),
            "rename onto itself"
        );
    }

    #[test]
    fn rename_replaces_files_and_empty_directories_only() {
        let mut u = Uploads::new(t(0));
        let f = u.create(Id::ROOT, "f", t(1)).expect("create");
        let g = u.create(Id::ROOT, "g", t(1)).expect("create");
        let dir = u.mkdir(Id::ROOT, "d", t(1)).expect("mkdir");
        let full = u.mkdir(Id::ROOT, "e", t(1)).expect("mkdir");
        u.create(full, "x", t(1)).expect("create");

        assert_eq!(
            u.rename(Id::ROOT, "f", Id::ROOT, "g", true),
            Err(Error::Exists)
        );
        assert_eq!(
            u.rename(Id::ROOT, "f", Id::ROOT, "d", false),
            Err(Error::IsDir)
        );
        assert_eq!(
            u.rename(Id::ROOT, "d", Id::ROOT, "f", false),
            Err(Error::NotDir)
        );
        assert_eq!(
            u.rename(Id::ROOT, "d", Id::ROOT, "e", false),
            Err(Error::NotEmpty)
        );
        assert_eq!(u.rename(Id::ROOT, "f", Id::ROOT, "g", false), Ok(Some(g)));
        assert_eq!(u.get(g), None);
        assert_eq!(u.lookup(Id::ROOT, "g"), Ok(f));
        let empty = u.mkdir(Id::ROOT, "empty", t(1)).expect("mkdir");
        assert_eq!(
            u.rename(Id::ROOT, "d", Id::ROOT, "empty", false),
            Ok(Some(empty))
        );
        assert_eq!(u.lookup(Id::ROOT, "empty"), Ok(dir));
    }

    #[test]
    fn a_directory_cannot_move_into_itself() {
        let mut u = Uploads::new(t(0));
        let a = u.mkdir(Id::ROOT, "a", t(1)).expect("mkdir");
        let b = u.mkdir(a, "b", t(1)).expect("mkdir");

        assert_eq!(u.rename(Id::ROOT, "a", a, "x", false), Err(Error::Invalid));
        assert_eq!(u.rename(Id::ROOT, "a", b, "x", false), Err(Error::Invalid));
        assert_eq!(u.lookup(Id::ROOT, "a"), Ok(a));
    }

    #[test]
    fn a_store_settles_only_its_own_generation() {
        let mut u = Uploads::new(t(0));
        let f = u.create(Id::ROOT, "f", t(1)).expect("create");
        u.change(f).expect("file");
        let g = u.begin(f).expect("file");
        assert!(u.stored(f, g, key("1.2.3.4"), t(5)));
        let file = |u: &Uploads| match &u.get(f).expect("live").kind {
            Kind::File(x) => x.clone(),
            Kind::Dir(_) => panic!("file expected"),
        };
        assert_eq!(file(&u).stored, Some((key("1.2.3.4"), t(5))));
        assert!(!file(&u).dirty);

        u.change(f).expect("file");
        let g = u.begin(f).expect("file");
        u.change(f).expect("file");
        assert!(!u.stored(f, g, key("1.2.3.5"), t(6)), "a newer change wins");
        assert!(!u.failed(f, g));
        assert_eq!(file(&u).stored, Some((key("1.2.3.4"), t(5))));
        assert!(file(&u).dirty);

        let g = u.begin(f).expect("file");
        assert!(u.failed(f, g));
        assert!(file(&u).failed);
        u.change(f).expect("file");
        assert!(!file(&u).failed, "a change clears the failure");
        let g = u.begin(f).expect("file");
        assert!(
            u.stored(f, g, key("1.2.3.7"), t(8)),
            "a new store remaps the entry"
        );
        assert_eq!(file(&u).stored, Some((key("1.2.3.7"), t(8))));
        u.change(f).expect("file");

        let g = u.begin(f).expect("file");
        u.unlink(Id::ROOT, "f").expect("unlink");
        assert!(
            !u.stored(f, g, key("1.2.3.6"), t(7)),
            "a removed entry stays removed"
        );
        assert_eq!(u.begin(Id::ROOT), Err(Error::IsDir));
    }

    #[test]
    fn remove_takes_a_file_by_id_only() {
        let mut u = Uploads::new(t(0));
        let d = u.mkdir(Id::ROOT, "d", t(1)).expect("mkdir");
        let f = u.create(d, "f", t(1)).expect("create");
        u.rename(d, "f", Id::ROOT, "moved", false).expect("rename");

        assert!(!u.remove(d));
        assert!(u.remove(f));
        assert!(!u.remove(f));
        assert_eq!(u.lookup(Id::ROOT, "moved"), Err(Error::NotFound));
    }

    #[derive(Debug, Clone)]
    enum Op {
        Mkdir(usize, &'static str),
        Create(usize, &'static str),
        Unlink(usize, &'static str),
        Rmdir(usize, &'static str),
        Rename(usize, &'static str, usize, &'static str, bool),
        Remove(usize),
    }

    fn op() -> impl Strategy<Value = Op> {
        let name = || select(vec!["a", "b", "c"]);
        let at = || 0..16_usize;
        prop_oneof![
            (at(), name()).prop_map(|(d, n)| Op::Mkdir(d, n)),
            (at(), name()).prop_map(|(d, n)| Op::Create(d, n)),
            (at(), name()).prop_map(|(d, n)| Op::Unlink(d, n)),
            (at(), name()).prop_map(|(d, n)| Op::Rmdir(d, n)),
            (at(), name(), at(), name(), any::<bool>())
                .prop_map(|(d, n, t, m, x)| Op::Rename(d, n, t, m, x)),
            at().prop_map(Op::Remove),
        ]
    }

    /// Every entry is listed once under its name by its parent, and reaches the root.
    fn consistent(u: &Uploads) -> Result<(), TestCaseError> {
        for (&id, e) in &u.entries {
            if id != Id::ROOT {
                prop_assert_eq!(u.lookup(e.parent, &e.name), Ok(id));
                let mut at = id;
                let mut steps = 0;
                while let Some(p) = u.parent(at) {
                    at = p;
                    steps += 1;
                    prop_assert!(steps <= u.entries.len(), "cycle at {:?}", id);
                }
                prop_assert_eq!(at, Id::ROOT);
            }
            if let Kind::Dir(c) = &e.kind {
                for (n, child) in c {
                    let ce = u.get(*child);
                    prop_assert!(ce.is_some_and(|ce| ce.parent == id && &ce.name == n));
                }
            }
        }
        Ok(())
    }

    proptest! {
        #[test]
        fn any_sequence_of_operations_keeps_the_tree_consistent(
            ops in proptest::collection::vec(op(), 0..64),
        ) {
            let mut u = Uploads::new(t(0));
            let mut ids = vec![Id::ROOT];
            for op in ops {
                let pick = |i: usize| ids[i % ids.len()];
                match op {
                    Op::Mkdir(d, n) => ids.extend(u.mkdir(pick(d), n, t(1))),
                    Op::Create(d, n) => ids.extend(u.create(pick(d), n, t(1))),
                    Op::Unlink(d, n) => { let _ = u.unlink(pick(d), n); }
                    Op::Rmdir(d, n) => { let _ = u.rmdir(pick(d), n); }
                    Op::Rename(d, n, to, m, x) => {
                        let before = u.lookup(pick(d), n);
                        if let (Ok(id), Ok(_)) = (before, u.rename(pick(d), n, pick(to), m, x)) {
                            prop_assert_eq!(u.lookup(pick(to), m), Ok(id));
                        }
                    }
                    Op::Remove(i) => { u.remove(pick(i)); }
                }
                consistent(&u)?;
            }
        }
    }
}
