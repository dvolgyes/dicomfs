//! The disk tier: answers kept in files, so that they outlive the mount.
//!
//! Layout: `<root>/v1/<sha256(backend id)>/<blobs|lists>/<aa>/<sha256(key)>`. File names
//! hold no server text. A file is a magic line, a JSON header line with the key, the payload
//! size and its SHA-256, and the payload.
//!
//! A read checks the key, the size and the hash. A file that fails is removed and counts as
//! absent. This detects corruption and torn writes, not changes by the same user. A write
//! goes to a temporary file that is renamed into place, so readers see whole files only.
//! Writes are not synced: a write that a crash loses or tears fails the check later.
//!
//! The root must be a directory of the user that others cannot access. Directories are
//! created 0700, files 0600, and files are opened without following symbolic links.
//! The tier keeps at most its byte limit and removes the least recently used files first.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
};

use crate::domain::BackendId;
use nix::fcntl::OFlag;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cache::{activity::Snapshot, store::Key};

const MAGIC: &[u8] = b"dicomfs cache 1\n";
const VERSION: &str = "v1";
const TEMP: &str = ".tmp";

/// Where and how much the disk tier keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskOptions {
    /// Root directory. It must belong to the user and be closed to others (mode 0700).
    pub dir: PathBuf,
    /// Most bytes kept on disk.
    pub max: u64,
    /// Validity of instance content on disk, from its retrieval.
    pub blob_ttl: Duration,
}

/// The disk tier of one backend.
#[derive(Debug)]
pub struct Disk {
    dir: PathBuf,
    max: u64,
    blob_ttl: Duration,
    index: Mutex<Index>,
}

/// What is kept besides the payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Meta {
    /// Completion of the backend answer.
    pub(crate) at: SystemTime,
    /// The version of a content entry: see [`crate::cache::store::Entry`].
    pub(crate) version: u64,
    /// The record of the listing's scope when it was kept.
    pub(crate) scope: Option<Snapshot>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Header {
    key: Key,
    size: u64,
    sha256: String,
    meta: Meta,
}

/// Files with their sizes, in order of last use.
#[derive(Debug, Default)]
struct Index {
    files: HashMap<PathBuf, (u64, u64)>,
    order: BTreeMap<u64, PathBuf>,
    tick: u64,
    bytes: u64,
}

impl Disk {
    /// Opens the tier of backend `id` under `o.dir`, and creates the directories it lacks.
    ///
    /// Fails when the root is not a directory of the user closed to others.
    pub fn open(o: &DiskOptions, id: &BackendId) -> io::Result<Disk> {
        private(&o.dir)?;
        let dir = o.dir.join(VERSION).join(hex(&Sha256::digest(id.as_str())));
        mkdir(&dir)?;
        let mut found = Vec::new();
        for kind in ["blobs", "lists"] {
            scan(&dir.join(kind), &mut found)?;
        }
        found.sort();
        let disk = Disk {
            dir,
            max: o.max,
            blob_ttl: o.blob_ttl,
            index: Mutex::default(),
        };
        {
            let mut index = disk.lock();
            for (_, path, size) in found {
                index.add(path, size);
            }
        }
        disk.evict();
        Ok(disk)
    }

    pub(crate) fn blob_ttl(&self) -> Duration {
        self.blob_ttl
    }

    /// The stored answer of `key`. A file that fails the checks is removed.
    pub(crate) fn get(&self, key: &Key) -> Option<(Meta, Vec<u8>)> {
        let path = self.path(key);
        match read(&path, key, self.max) {
            Ok(Some(found)) => {
                self.lock().touch(&path);
                Some(found)
            }
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(error = %e, "removing an invalid disk cache entry");
                self.remove(key);
                None
            }
        }
    }

    /// Keeps `payload` as the answer of `key`, then removes the least recently used files
    /// beyond the byte limit. An entry above the limit is not kept.
    pub(crate) fn put(&self, key: &Key, meta: Meta, payload: &[u8]) -> io::Result<()> {
        let path = self.path(key);
        let header = Header {
            key: key.clone(),
            size: payload.len() as u64,
            sha256: hex(&Sha256::digest(payload)),
            meta,
        };
        let head = serde_json::to_vec(&header).map_err(io::Error::other)?;
        let size = (MAGIC.len() + head.len() + 1 + payload.len()) as u64;
        if size > self.max {
            return Ok(());
        }
        let parent = path.parent().unwrap_or(&self.dir);
        mkdir(parent)?;
        let mut t = tempfile::Builder::new().prefix(TEMP).tempfile_in(parent)?;
        t.write_all(MAGIC)?;
        t.write_all(&head)?;
        t.write_all(b"\n")?;
        t.write_all(payload)?;
        t.persist(&path).map_err(|e| e.error)?;
        self.lock().add(path, size);
        self.evict();
        Ok(())
    }

    pub(crate) fn remove(&self, key: &Key) {
        let path = self.path(key);
        self.lock().forget(&path);
        discard(&path);
    }

    fn evict(&self) {
        loop {
            let victim = {
                let mut index = self.lock();
                if index.bytes <= self.max {
                    return;
                }
                let Some((_, p)) = index.order.pop_first() else {
                    return;
                };
                index.forget(&p);
                p
            };
            discard(&victim);
        }
    }

    fn path(&self, key: &Key) -> PathBuf {
        let kind = match key {
            Key::Content(_) => "blobs",
            _ => "lists",
        };
        let name = hex(&Sha256::digest(serde_json::to_vec(key).unwrap_or_default()));
        self.dir.join(kind).join(&name[..2]).join(name)
    }

    fn lock(&self) -> MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Index {
    fn add(&mut self, path: PathBuf, size: u64) {
        self.forget(&path);
        self.tick += 1;
        self.order.insert(self.tick, path.clone());
        self.files.insert(path, (size, self.tick));
        self.bytes += size;
    }

    fn touch(&mut self, path: &Path) {
        if let Some((_, used)) = self.files.get_mut(path) {
            self.order.remove(used);
            self.tick += 1;
            *used = self.tick;
            self.order.insert(self.tick, path.to_owned());
        }
    }

    fn forget(&mut self, path: &Path) {
        if let Some((size, used)) = self.files.remove(path) {
            self.order.remove(&used);
            self.bytes -= size;
        }
    }
}

/// Removes the disk tier under `root`: every backend's files. Without a tier, does nothing.
///
/// Fails when the root is not a directory of the user closed to others.
pub fn clear(root: &Path) -> io::Result<()> {
    match fs::metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        _ => private(root)?,
    }
    match fs::remove_dir_all(root.join(VERSION)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Creates `root` if needed, and checks that it is a directory of the user closed to others.
fn private(root: &Path) -> io::Result<()> {
    mkdir(root)?;
    let m = fs::metadata(root)?;
    if !m.is_dir() || m.uid() != nix::unistd::geteuid().as_raw() || m.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "the disk cache {} must be a directory of yours that only you can access \
                 (chmod 700)",
                root.display()
            ),
        ));
    }
    Ok(())
}

fn mkdir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Collects the entry files below `dir` as (last use, path, size), and removes temporary
/// files that an interrupted write left.
fn scan(dir: &Path, out: &mut Vec<(SystemTime, PathBuf, u64)>) -> io::Result<()> {
    let subs = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        r => r?,
    };
    for sub in subs {
        let sub = sub?;
        if !sub.file_type()?.is_dir() {
            continue;
        }
        for f in fs::read_dir(sub.path())? {
            let f = f?;
            let m = f.metadata()?;
            if !m.is_file() {
                continue;
            }
            if f.file_name().to_string_lossy().starts_with(TEMP) {
                discard(&f.path());
            } else {
                out.push((m.modified()?, f.path(), m.len()));
            }
        }
    }
    Ok(())
}

/// Reads and checks the file of `key`: `None` if absent, an error if invalid.
fn read(path: &Path, key: &Key, limit: u64) -> io::Result<Option<(Meta, Vec<u8>)>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OFlag::O_NOFOLLOW.bits())
        .open(path);
    let mut file = match file {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        f => f?,
    };
    let m = file.metadata()?;
    if !m.is_file() || m.len() > limit {
        return Err(invalid("not a regular file within the size limit"));
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    used(&file);
    let rest = data
        .strip_prefix(MAGIC)
        .ok_or_else(|| invalid("unknown format"))?;
    let end = rest
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| invalid("no header"))?;
    let header: Header = serde_json::from_slice(&rest[..end]).map_err(|_| invalid("header"))?;
    let payload = &rest[end + 1..];
    if header.key != *key {
        return Err(invalid("another key"));
    }
    if header.size != payload.len() as u64 || header.sha256 != hex(&Sha256::digest(payload)) {
        return Err(invalid("size or hash mismatch"));
    }
    let start = MAGIC.len() + end + 1;
    data.drain(..start);
    Ok(Some((header.meta, data)))
}

/// Marks a file as used now, so that its use order survives a remount.
fn used(file: &File) {
    let _ = file.set_modified(SystemTime::now());
}

fn discard(path: &Path) {
    if let Err(e) = fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(error = %e, "cannot remove a disk cache file");
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use crate::domain::Uid;
    use tempfile::TempDir;

    use super::*;

    fn key(n: u32) -> Key {
        Key::Series(Uid::parse(&format!("1.{n}")).expect("UID"))
    }

    fn meta() -> Meta {
        Meta {
            at: SystemTime::UNIX_EPOCH,
            version: 7,
            scope: None,
        }
    }

    fn root() -> TempDir {
        tempfile::tempdir().expect("temp dir")
    }

    fn open(root: &Path, max: u64) -> Disk {
        let o = DiskOptions {
            dir: root.join("cache"),
            max,
            blob_ttl: Duration::from_hours(1),
        };
        Disk::open(&o, &BackendId::new("test", "a")).expect("private root")
    }

    #[test]
    fn entries_outlive_the_disk_value() {
        let r = root();
        open(r.path(), 1 << 20)
            .put(&key(1), meta(), b"payload")
            .expect("put");
        let d = open(r.path(), 1 << 20);
        let (m, payload) = d.get(&key(1)).expect("kept");
        assert_eq!((m.version, payload), (7, b"payload".to_vec()));
        assert!(d.get(&key(2)).is_none());
        let mode = fs::metadata(d.path(&key(1))).expect("file").mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_damaged_entry_is_removed_and_absent() {
        let r = root();
        let d = open(r.path(), 1 << 20);
        d.put(&key(1), meta(), b"payload").expect("put");
        let p = d.path(&key(1));
        let mut data = fs::read(&p).expect("read");
        *data.last_mut().expect("payload") ^= 1;
        fs::write(&p, &data).expect("write");
        assert!(d.get(&key(1)).is_none());
        assert!(!p.exists());
        d.put(&key(1), meta(), b"payload").expect("put");
        fs::write(&p, &data[..data.len() - 1]).expect("truncate");
        assert!(d.get(&key(1)).is_none(), "a torn write");
        assert_eq!(d.lock().bytes, 0);
    }

    #[test]
    fn the_file_of_another_key_is_refused() {
        let r = root();
        let d = open(r.path(), 1 << 20);
        d.put(&key(1), meta(), b"one").expect("put");
        d.put(&key(2), meta(), b"two").expect("put");
        fs::rename(d.path(&key(2)), d.path(&key(1))).expect("rename");
        assert!(d.get(&key(1)).is_none());
    }

    #[test]
    fn a_symbolic_link_is_not_followed() {
        let r = root();
        let d = open(r.path(), 1 << 20);
        d.put(&key(1), meta(), b"payload").expect("put");
        let p = d.path(&key(1));
        let elsewhere = r.path().join("elsewhere");
        fs::rename(&p, &elsewhere).expect("move");
        std::os::unix::fs::symlink(&elsewhere, &p).expect("link");
        assert!(d.get(&key(1)).is_none());
        assert!(elsewhere.exists(), "the link target stays");
    }

    #[test]
    fn the_root_must_be_private() {
        let r = root();
        let o = |dir: PathBuf| DiskOptions {
            dir,
            max: 1,
            blob_ttl: Duration::ZERO,
        };
        let id = BackendId::new("test", "a");
        let fresh = r.path().join("new");
        Disk::open(&o(fresh.clone()), &id).expect("created private");
        assert_eq!(fs::metadata(&fresh).expect("dir").mode() & 0o777, 0o700);

        let shared = r.path().join("shared");
        fs::create_dir(&shared).expect("mkdir");
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).expect("chmod");
        let e = Disk::open(&o(shared.clone()), &id).expect_err("group can enter");
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(e.to_string().contains("chmod 700"), "{e}");
        assert_eq!(clear(&shared).map_err(|e| e.kind()), Err(e.kind()));

        let file = r.path().join("file");
        fs::write(&file, b"").expect("write");
        assert!(Disk::open(&o(file), &id).is_err());
    }

    #[test]
    fn the_least_recently_used_files_go_first() {
        let r = root();
        let d = open(r.path(), 1 << 20);
        d.put(&key(1), meta(), &[0; 1000]).expect("put");
        let size = fs::metadata(d.path(&key(1))).expect("file").len();
        let d = open(r.path(), 3 * size + size / 2);
        d.put(&key(2), meta(), &[0; 1000]).expect("put");
        d.put(&key(3), meta(), &[0; 1000]).expect("put");
        assert!(d.get(&key(1)).is_some());
        d.put(&key(4), meta(), &[0; 1000]).expect("put");
        assert!(d.get(&key(2)).is_none());
        for k in [1, 3, 4] {
            assert!(d.get(&key(k)).is_some(), "{k}");
        }
        assert_eq!(d.lock().bytes, 3 * size);
        let big = vec![0; usize::try_from(4 * size).expect("small")];
        d.put(&key(5), meta(), &big).expect("put");
        assert!(d.get(&key(5)).is_none(), "above the limit");
        assert!(d.get(&key(1)).is_some(), "replaced nothing");

        let small = open(r.path(), size);
        assert_eq!(small.lock().bytes, size, "a reopen applies the limit");
    }

    #[test]
    fn interrupted_writes_are_removed_at_open() {
        let r = root();
        let d = open(r.path(), 1 << 20);
        d.put(&key(1), meta(), b"payload").expect("put");
        let p = d.path(&key(1));
        let temp = p.with_file_name(".tmpXYZ");
        fs::write(&temp, b"half").expect("write");
        let d = open(r.path(), 1 << 20);
        assert!(!temp.exists());
        assert!(d.get(&key(1)).is_some());
    }

    #[test]
    fn clear_removes_every_entry() {
        let r = root();
        let d = open(r.path(), 1 << 20);
        d.put(&key(1), meta(), b"payload").expect("put");
        clear(&r.path().join("cache")).expect("clear");
        assert!(open(r.path(), 1 << 20).get(&key(1)).is_none());
        clear(&r.path().join("absent")).expect("nothing to clear");
        assert!(!r.path().join("absent").exists());
    }
}
