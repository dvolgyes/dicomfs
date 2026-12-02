//! The content of open `upload/` files and its stores on the server.
//!
//! An open file keeps its content in an unnamed spool file. A file that holds a stored
//! instance fills its spool from the server only when a read, a write or a size change needs
//! the old content, so `cp` onto it never fetches. Every operation on one file holds the
//! file's lock, so no byte changes between validation and the end of the store.
//!
//! The close of a handle with write access (`flush`) and `fsync` store a changed file and
//! return the error of a failed store. A file without a readable identity fails with
//! `EINVAL` before anything is sent: a file that is not DICOM, and an empty file, also one
//! that was never written. With `verify`, every file that is not complete Part 10 DICOM
//! fails the same way. A shell redirect closes its first, still empty, descriptor with that
//! error and stores at the close after the write. The last release stores a file that is
//! still changed, and removes from `upload/` a file without a successful store. A failed file
//! stays until then, because the other handles of a forked or duplicated writer can still
//! complete it.

use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File},
    io,
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use dicomfs_cache::CachedBackend;
use dicomfs_core::{Item, Upload, identify, validate};
use dicomfs_vfs::{Node, Tree};
use fuser::Errno;
use tokio::{
    io::{AsyncSeekExt, BufReader},
    sync::{Mutex as Lock, Semaphore},
};

use crate::errno::{errno, invalid, io, rejected};

/// Bytes of the spool read at a time while a file is sent. The senders take smaller parts.
const READ_AHEAD: usize = 1 << 20;

/// Where and how the files written to `upload/` are stored.
#[derive(Debug, Clone)]
pub struct Uploading {
    pub to: Arc<dyn Upload>,
    /// Directory of the spool files. It is created if needed and must be private to the user.
    pub spool: PathBuf,
    /// Largest file accepted, in bytes.
    pub max_bytes: u64,
    /// Most stores at a time; at least 1.
    pub concurrency: usize,
    /// Checks the whole file before a store. Otherwise only its identity is read, and the
    /// server decides about the rest.
    pub verify: bool,
}

#[derive(Debug)]
pub(crate) struct Writes {
    to: Arc<dyn Upload>,
    tree: Tree,
    cache: Arc<CachedBackend>,
    spool: PathBuf,
    max: u64,
    verify: bool,
    permits: Semaphore,
    open: Mutex<HashMap<u64, Slot>>,
}

/// The spool of one file and its users: open handles and size changes in progress.
#[derive(Debug)]
struct Slot {
    users: usize,
    spool: Arc<Lock<Spool>>,
}

/// The content of an open file; no file until it is needed for a file that holds a stored
/// instance.
#[derive(Debug, Default)]
struct Spool {
    file: Option<File>,
    len: u64,
}

impl Spool {
    fn file(&self) -> Result<&File, Errno> {
        self.file.as_ref().ok_or(Errno::EIO)
    }

    fn read(&self, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let end = offset.saturating_add(u64::from(size)).min(self.len);
        let n = usize::try_from(end.saturating_sub(offset)).map_err(|_| Errno::EINVAL)?;
        let mut buf = vec![0; n];
        self.file()?
            .read_exact_at(&mut buf, offset)
            .map_err(|e| io(&e))?;
        Ok(buf)
    }
}

impl Writes {
    /// Fails when the spool directory cannot be created or is not private to the user.
    pub(crate) fn new(u: Uploading, tree: Tree, cache: Arc<CachedBackend>) -> io::Result<Self> {
        private(&u.spool)?;
        Ok(Self {
            to: u.to,
            tree,
            cache,
            spool: u.spool,
            max: u.max_bytes,
            verify: u.verify,
            permits: Semaphore::new(u.concurrency.max(1)),
            open: Mutex::default(),
        })
    }

    /// An empty spool for a new file.
    pub(crate) fn blank(&self) -> Result<File, Errno> {
        tempfile::tempfile_in(&self.spool).map_err(|e| io(&e))
    }

    /// Adds a user of the file `ino`. `file` is the content of a file that has no users yet.
    pub(crate) fn attach(&self, ino: u64, file: Option<File>) {
        let mut open = self.slots();
        let slot = open.entry(ino).or_insert_with(|| Slot {
            users: 0,
            spool: Arc::new(Lock::new(Spool { file, len: 0 })),
        });
        slot.users += 1;
    }

    /// Sets the size, as `truncate` does. Size 0 needs no old content.
    pub(crate) async fn resize(&self, ino: u64, node: &Node, size: u64) -> Result<(), Errno> {
        if size > self.max {
            return Err(Errno::EFBIG);
        }
        let spool = self.spool(ino)?;
        let mut s = spool.lock().await;
        if size == 0 {
            s.file = Some(self.blank()?);
        } else {
            self.fill(node, &mut s).await?;
            s.file()?.set_len(size).map_err(|e| io(&e))?;
        }
        s.len = size;
        self.tree.change(node);
        Ok(())
    }

    /// Sets the size of a file that may have no open handle: a change without a handle is
    /// stored at once, and its store error is returned.
    pub(crate) async fn truncate(&self, ino: u64, node: &Node, size: u64) -> Result<(), Errno> {
        self.attach(ino, None);
        let done = self.resize(ino, node, size).await;
        let closed = self.close(ino, node).await;
        done.and(closed)
    }

    /// Up to `size` bytes from `offset`, and the size of the file.
    pub(crate) async fn read(
        &self,
        ino: u64,
        node: &Node,
        offset: u64,
        size: u32,
    ) -> Result<(Vec<u8>, u64), Errno> {
        let spool = self.spool(ino)?;
        let mut s = spool.lock().await;
        self.fill(node, &mut s).await?;
        Ok((s.read(offset, size)?, s.len))
    }

    /// Writes `data` at `offset`, or at the end without one, and returns the new size.
    pub(crate) async fn write(
        &self,
        ino: u64,
        node: &Node,
        offset: Option<u64>,
        data: &[u8],
    ) -> Result<u64, Errno> {
        let spool = self.spool(ino)?;
        let mut s = spool.lock().await;
        self.fill(node, &mut s).await?;
        let at = offset.unwrap_or(s.len);
        let end = at
            .checked_add(data.len() as u64)
            .filter(|end| *end <= self.max)
            .ok_or(Errno::EFBIG)?;
        s.file()?.write_all_at(data, at).map_err(|e| io(&e))?;
        s.len = s.len.max(end);
        self.tree.change(node);
        Ok(s.len)
    }

    /// Stores the file if it changed since its last store. A file that was never written and
    /// never stored fails with `EINVAL`.
    pub(crate) async fn flush(&self, ino: u64, node: &Node) -> Result<(), Errno> {
        let spool = self.spool(ino)?;
        let s = spool.lock().await;
        match self.tree.upload(node) {
            Some(f) if f.dirty => self.store(ino, node, &s).await,
            Some(f) if f.stored.is_none() => Err(Errno::EINVAL),
            _ => Ok(()),
        }
    }

    /// Ends one use of the file. The last one stores a changed file, removes a file without a
    /// successful store from `upload/`, and drops the spool.
    pub(crate) async fn close(&self, ino: u64, node: &Node) -> Result<(), Errno> {
        let spool = self.spool(ino)?;
        if !self.detach(ino) {
            return Ok(());
        }
        let s = spool.lock().await;
        let done = if self.dirty(node) {
            self.store(ino, node, &s).await
        } else {
            Ok(())
        };
        if self
            .tree
            .upload(node)
            .is_some_and(|f| f.failed || f.stored.is_none())
        {
            self.tree.remove(node);
        }
        drop(s);
        self.forget(ino);
        done
    }

    fn dirty(&self, node: &Node) -> bool {
        self.tree.upload(node).is_some_and(|f| f.dirty)
    }

    /// Validates and sends the content, then records the outcome. A file that left `upload/`
    /// is not stored.
    async fn store(&self, ino: u64, node: &Node, s: &Spool) -> Result<(), Errno> {
        let Some(generation) = self.tree.begin(node) else {
            return Ok(());
        };
        match self.send(ino, s).await {
            Ok(item) => {
                self.tree.stored(node, generation, item.key.clone());
                self.cache.stored(&item).await;
                Ok(())
            }
            Err(e) => {
                self.tree.failed(node, generation);
                Err(e)
            }
        }
    }

    async fn send(&self, ino: u64, s: &Spool) -> Result<Item, Errno> {
        let f = s.file()?;
        let _permit = self.permits.acquire().await.map_err(|_| Errno::EIO)?;
        let check = f.try_clone().map_err(|e| io(&e))?;
        let max = self.max;
        let verify = self.verify;
        let item = tokio::task::spawn_blocking(move || {
            if verify {
                validate(&check, max)
            } else {
                identify(&check, max)
            }
        })
        .await
        .map_err(|_| Errno::EIO)?
        .map_err(|e| {
            tracing::warn!(ino, error = %e, "refused a file in upload/ before sending it");
            invalid(&e)
        })?;
        let mut file = tokio::fs::File::from_std(f.try_clone().map_err(|e| io(&e))?);
        file.rewind().await.map_err(|e| io(&e))?;
        let mut src = BufReader::with_capacity(READ_AHEAD, file);
        match self.to.store(&mut src, &item).await {
            Ok(r) => {
                for w in &r.warnings {
                    tracing::warn!(ino, warning = %w, "the server stored a file with a warning");
                }
                Ok(item)
            }
            Err(e) => {
                tracing::warn!(ino, error = %e, "the server did not store a file");
                Err(rejected(&e))
            }
        }
    }

    /// Loads the stored instance into a spool that has no file yet.
    async fn fill(&self, node: &Node, s: &mut Spool) -> Result<(), Errno> {
        if s.file.is_some() {
            return Ok(());
        }
        let content = self.tree.file(node).ok_or(Errno::ENOENT)?;
        let mut data = Vec::new();
        self.tree.content(&content, &mut data).await.map_err(|e| {
            tracing::warn!(error = %e, "fetching a stored file of upload/ failed");
            errno(&e)
        })?;
        let f = self.blank()?;
        f.write_all_at(&data, 0).map_err(|e| io(&e))?;
        s.len = data.len() as u64;
        s.file = Some(f);
        Ok(())
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<u64, Slot>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn spool(&self, ino: u64) -> Result<Arc<Lock<Spool>>, Errno> {
        let open = self.slots();
        open.get(&ino)
            .map(|s| Arc::clone(&s.spool))
            .ok_or(Errno::EBADF)
    }

    /// Removes a user. Returns whether it was the last; the slot stays until [`Self::forget`],
    /// so that a new user waits for the last release to finish.
    fn detach(&self, ino: u64) -> bool {
        let mut open = self.slots();
        open.get_mut(&ino).is_some_and(|s| {
            s.users = s.users.saturating_sub(1);
            s.users == 0
        })
    }

    fn forget(&self, ino: u64) {
        let mut open = self.slots();
        if open.get(&ino).is_some_and(|s| s.users == 0) {
            open.remove(&ino);
        }
    }
}

/// Creates `dir` if needed and checks that it is a directory of the user closed to others.
fn private(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let m = fs::metadata(dir)?;
    if !m.is_dir() || m.uid() != nix::unistd::geteuid().as_raw() || m.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "the upload spool {} must be a directory of yours that only you can access \
                 (chmod 700)",
                dir.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).expect("stat").mode() & 0o7777
    }

    #[test]
    fn the_spool_is_a_directory_only_the_user_can_access() {
        let t = tempfile::tempdir().expect("temporary directory");
        let new = t.path().join("a/b");
        private(&new).expect("a new spool");
        assert_eq!(mode(&new), 0o700);
        private(&new).expect("an existing private spool");

        for open in [0o750, 0o705, 0o777] {
            fs::set_permissions(&new, fs::Permissions::from_mode(open)).expect("chmod");
            let e = private(&new).expect_err("a spool that others can access");
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{open:o}");
        }
        let file = t.path().join("file");
        fs::write(&file, b"").expect("file");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("chmod");
        assert!(private(&file).is_err(), "a file is no spool");
    }
}
