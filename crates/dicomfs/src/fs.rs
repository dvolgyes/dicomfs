//! The FUSE adapter: kernel requests in, tree operations out.
//!
//! No callback waits for the backend. A callback that needs it moves its reply into a Tokio
//! task, and the task replies, so the kernel can send more requests while one is slow.
//!
//! A file of unknown size shows size 0 with attribute validity 0, so tools that trust
//! `st_size` ask again. Its first `open` fetches the content, opens with direct I/O (reads go
//! to the end of the data, not to the reported size), and then invalidates the kernel's
//! attributes, so the next `stat` shows the real size.

use std::{
    collections::HashMap,
    ffi::OsStr,
    io,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, SystemTime},
};

use dicomfs_core::BackendError;
use dicomfs_vfs::{Attr, Entry, Kind, Node, Tree};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags,
    KernelConfig, LockOwner, Notifier, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, Request,
};
use tokio::runtime::Handle;

use crate::{
    errno::errno,
    inodes::{Inodes, ROOT},
};

const BLOCK: u32 = 4096;

/// What the adapter needs besides the tree.
#[derive(Debug)]
pub(crate) struct Setup {
    pub(crate) rt: Handle,
    pub(crate) notifier: Arc<OnceLock<Notifier>>,
    pub(crate) owner: (u32, u32),
    pub(crate) kernel_ttl: Duration,
    pub(crate) max_idle: usize,
    pub(crate) mounted: SystemTime,
}

#[derive(Debug)]
pub(crate) struct Fs {
    shared: Arc<Shared>,
    rt: Handle,
}

#[derive(Debug)]
struct Shared {
    tree: Tree,
    state: Mutex<State>,
    notifier: Arc<OnceLock<Notifier>>,
    owner: (u32, u32),
    ttl: Duration,
    mounted: SystemTime,
}

#[derive(Debug)]
struct State {
    inodes: Inodes,
    dirs: Handles<Vec<Entry>>,
    files: Handles<Arc<[u8]>>,
}

/// Open handles: directory snapshots and file contents.
#[derive(Debug)]
struct Handles<T> {
    next: u64,
    open: HashMap<u64, T>,
}

impl<T> Handles<T> {
    fn new() -> Self {
        Self {
            next: 1,
            open: HashMap::new(),
        }
    }

    fn insert(&mut self, v: T) -> u64 {
        let fh = self.next;
        self.next += 1;
        self.open.insert(fh, v);
        fh
    }
}

impl Fs {
    pub(crate) fn new(tree: Tree, s: Setup) -> Self {
        let shared = Shared {
            tree,
            state: Mutex::new(State {
                inodes: Inodes::new(s.max_idle),
                dirs: Handles::new(),
                files: Handles::new(),
            }),
            notifier: s.notifier,
            owner: s.owner,
            ttl: s.kernel_ttl,
            mounted: s.mounted,
        };
        Self {
            shared: Arc::new(shared),
            rt: s.rt,
        }
    }

    fn node(&self, ino: INodeNo) -> Option<Node> {
        self.shared.state().inodes.node(ino.0).cloned()
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.rt.spawn(task);
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Kernel validity and attributes of `ino`, recording a size that `a` reports.
    fn attr(&self, ino: u64, a: &Attr) -> (Duration, FileAttr) {
        let size = {
            let mut st = self.state();
            if let Some(n) = a.size {
                st.inodes.set_size(ino, n);
            }
            st.inodes.size(ino)
        };
        let (kind, perm, nlink) = match a.kind {
            Kind::Dir => (FileType::Directory, 0o500, 2),
            Kind::File => (FileType::RegularFile, 0o400, 1),
        };
        let ttl = if a.kind == Kind::File && size.is_none() {
            Duration::ZERO
        } else {
            self.ttl
        };
        let size = size.unwrap_or(0);
        let attr = FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: self.mounted,
            mtime: a.time,
            ctime: a.time,
            crtime: a.time,
            kind,
            perm,
            nlink,
            uid: self.owner.0,
            gid: self.owner.1,
            rdev: 0,
            blksize: BLOCK,
            flags: 0,
        };
        (ttl, attr)
    }

    fn failed(op: &str, e: &BackendError) -> Errno {
        tracing::warn!(op, error = %e, "backend request failed");
        errno(e)
    }

    /// Drops the kernel's cached attributes of `ino`, outside the async workers.
    fn invalidate(&self, ino: u64) {
        let Some(n) = self.notifier.get().cloned() else {
            return;
        };
        tokio::task::spawn_blocking(move || {
            if let Err(e) = n.inval_inode(INodeNo(ino), 0, 0) {
                tracing::debug!(ino, error = %e, "inode invalidation failed");
            }
        });
    }
}

fn file_type(k: Kind) -> FileType {
    match k {
        Kind::Dir => FileType::Directory,
        Kind::File => FileType::RegularFile,
    }
}

impl Filesystem for Fs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        config
            .add_capabilities(InitFlags::FUSE_PARALLEL_DIROPS)
            .map_err(|_| io::Error::other("the kernel refused parallel directory operations"))
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (Some(dir), Some(name)) = (self.node(parent), name.to_str()) else {
            return reply.error(Errno::ENOENT);
        };
        let name = name.to_owned();
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            match s.tree.lookup(&dir, &name).await {
                Ok(Some(e)) => {
                    let ino = s.state().inodes.lookup(e.node);
                    let (ttl, attr) = s.attr(ino, &e.attr);
                    reply.entry(&ttl, &attr, Generation(0));
                }
                Ok(None) => reply.error(Errno::ENOENT),
                Err(e) => reply.error(Shared::failed("lookup", &e)),
            }
        });
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.shared.state().inodes.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let Some(node) = self.node(ino) else {
            return reply.error(Errno::ENOENT);
        };
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            match s.tree.attr(&node).await {
                Ok(Some(a)) => {
                    let (ttl, attr) = s.attr(ino.0, &a);
                    reply.attr(&ttl, &attr);
                }
                Ok(None) => reply.error(Errno::ENOENT),
                Err(e) => reply.error(Shared::failed("getattr", &e)),
            }
        });
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        _flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let Some(node) = self.node(ino) else {
            return reply.error(Errno::ENOENT);
        };
        let Some(content) = node.content() else {
            return reply.error(Errno::EISDIR);
        };
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            let mut data = Vec::new();
            if let Err(e) = s.tree.content(&content, &mut data).await {
                return reply.error(Shared::failed("open", &e));
            }
            let len = data.len() as u64;
            let (known, fh) = {
                let mut st = s.state();
                let known = st.inodes.size(ino.0) == Some(len);
                st.inodes.set_size(ino.0, len);
                (known, st.files.insert(Arc::from(data)))
            };
            if known {
                reply.opened(FileHandle(fh), FopenFlags::empty());
            } else {
                reply.opened(FileHandle(fh), FopenFlags::FOPEN_DIRECT_IO);
                s.invalidate(ino.0);
            }
        });
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(data) = self.shared.state().files.open.get(&fh.0).cloned() else {
            return reply.error(Errno::EBADF);
        };
        let start = usize::try_from(offset).map_or(data.len(), |o| o.min(data.len()));
        let end =
            usize::try_from(size).map_or(data.len(), |n| start.saturating_add(n).min(data.len()));
        reply.data(&data[start..end]);
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.shared.state().files.open.remove(&fh.0);
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let Some(node) = self.node(ino) else {
            return reply.error(Errno::ENOENT);
        };
        if node.content().is_some() {
            return reply.error(Errno::ENOTDIR);
        }
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            match s.tree.children(&node).await {
                Ok(list) => {
                    let fh = s.state().dirs.insert(list);
                    reply.opened(FileHandle(fh), FopenFlags::empty());
                }
                Err(e) => reply.error(Shared::failed("opendir", &e)),
            }
        });
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let mut st = self.shared.state();
        let State { inodes, dirs, .. } = &mut *st;
        let (Some(list), Some(node)) = (dirs.open.get(&fh.0), inodes.node(ino.0).cloned()) else {
            return reply.error(Errno::EBADF);
        };
        let up = node.parent().map_or(ROOT, |p| inodes.ino(p));
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for i in start..list.len() + 2 {
            let (child, kind, name) = match i {
                0 => (ino.0, FileType::Directory, "."),
                1 => (up, FileType::Directory, ".."),
                _ => {
                    let e = &list[i - 2];
                    (
                        inodes.ino(e.node.clone()),
                        file_type(e.attr.kind),
                        e.name.as_str(),
                    )
                }
            };
            if reply.add(INodeNo(child), i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.shared.state().dirs.open.remove(&fh.0);
        reply.ok();
    }
}
