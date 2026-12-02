//! The FUSE adapter: kernel requests in, tree operations out.
//!
//! No callback waits for the backend. A callback that needs it moves its reply into a Tokio
//! task, and the task replies, so the kernel can send more requests while one is slow.
//!
//! A file of unknown size shows size 0 with attribute validity 0, so tools that trust
//! `st_size` ask again. Its first `open` fetches the content, opens with direct I/O (reads go
//! to the end of the data, not to the reported size), and then invalidates the kernel's
//! attributes, so the next `stat` shows the real size.
//!
//! Listings carry attributes to the kernel (READDIRPLUS). `lookup` and `getattr` answer from
//! the listing and attributes the backend gave within the kernel TTL, so `ls -l` costs one
//! backend listing per directory. `opendir` always asks the tree, so listing freshness stays
//! with the layers below.

use std::{
    collections::HashMap,
    ffi::OsStr,
    io,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use dicomfs_core::BackendError;
use dicomfs_vfs::{Attr, Entry, Kind, Node, Tree};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags,
    KernelConfig, LockOwner, Notifier, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, Request,
};
use tokio::runtime::Handle;

use crate::{
    errno::errno,
    inodes::{Inodes, ROOT, Seen},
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
    mounted: SystemTime,
}

type Listing = Seen<Arc<[Entry]>>;

#[derive(Debug)]
struct State {
    inodes: Inodes,
    dirs: Handles<Listing>,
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

/// Kernel validities and attributes for one reply.
struct Answer {
    attr_ttl: Duration,
    entry_ttl: Duration,
    attr: FileAttr,
}

impl Fs {
    pub(crate) fn new(tree: Tree, s: Setup) -> Self {
        let shared = Shared {
            tree,
            state: Mutex::new(State {
                inodes: Inodes::new(s.max_idle, s.kernel_ttl),
                dirs: Handles::new(),
                files: Handles::new(),
            }),
            notifier: s.notifier,
            owner: s.owner,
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

    /// The snapshot behind a directory handle and the inode of the directory's parent.
    fn snapshot(&self, ino: INodeNo, fh: FileHandle) -> Option<(Listing, u64)> {
        let mut st = self.shared.state();
        let State { inodes, dirs, .. } = &mut *st;
        let list = dirs.open.get(&fh.0)?.clone();
        let up = inodes.node(ino.0)?.parent().map_or(ROOT, |p| inodes.ino(p));
        Some((list, up))
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records attributes of `ino` that the backend gave at `at` and builds the reply from
    /// the newest attributes known.
    fn answer(&self, ino: u64, a: &Attr, at: Instant) -> Answer {
        let now = Instant::now();
        let (a, left, size) = {
            let mut st = self.state();
            st.inodes.set_attr(ino, a, at);
            let (a, at) = st
                .inodes
                .attr(ino, now)
                .map_or((*a, at), |s| (s.value, s.at));
            let left = st.inodes.left(at, now).unwrap_or(Duration::ZERO);
            (a, left, st.inodes.size(ino))
        };
        let attr_ttl = if a.kind == Kind::File && size.is_none() {
            Duration::ZERO
        } else {
            left
        };
        Answer {
            attr_ttl,
            entry_ttl: left,
            attr: self.file_attr(ino, &a, size),
        }
    }

    fn file_attr(&self, ino: u64, a: &Attr, size: Option<u64>) -> FileAttr {
        let (kind, perm, nlink) = match a.kind {
            Kind::Dir => (FileType::Directory, 0o500, 2),
            Kind::File => (FileType::RegularFile, 0o400, 1),
        };
        let size = size.unwrap_or(0);
        FileAttr {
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
        }
    }

    /// Takes a kernel reference to the node of `e` and replies with it.
    fn entry(&self, e: &Entry, at: Instant, reply: ReplyEntry) {
        let ino = self.state().inodes.lookup(e.node.clone());
        let a = self.answer(ino, &e.attr, at);
        reply.entry_with_ttls(&a.attr_ttl, &a.entry_ttl, &a.attr, Generation(0));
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

fn first(offset: u64) -> usize {
    usize::try_from(offset).unwrap_or(usize::MAX)
}

impl Filesystem for Fs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        if config
            .add_capabilities(InitFlags::FUSE_DO_READDIRPLUS)
            .is_err()
        {
            tracing::info!("the kernel refused READDIRPLUS; listings carry no attributes");
        }
        config
            .add_capabilities(InitFlags::FUSE_PARALLEL_DIROPS)
            .map_err(|_| io::Error::other("the kernel refused parallel directory operations"))
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(name) = name.to_str() else {
            return reply.error(Errno::ENOENT);
        };
        let (dir, memo) = {
            let st = self.shared.state();
            let memo = st.inodes.listing(parent.0, Instant::now());
            (st.inodes.node(parent.0).cloned(), memo)
        };
        let Some(dir) = dir else {
            return reply.error(Errno::ENOENT);
        };
        if let Some(l) = memo
            && let Ok(i) = l.value.binary_search_by(|e| e.name.as_str().cmp(name))
        {
            return self.shared.entry(&l.value[i], l.at, reply);
        }
        let name = name.to_owned();
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            match s.tree.lookup(&dir, &name).await {
                Ok(Some(e)) => s.entry(&e, Instant::now(), reply),
                Ok(None) => reply.error(Errno::ENOENT),
                Err(e) => reply.error(Shared::failed("lookup", &e)),
            }
        });
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.shared.state().inodes.forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let (node, memo) = {
            let st = self.shared.state();
            let memo = st.inodes.attr(ino.0, Instant::now());
            (st.inodes.node(ino.0).cloned(), memo)
        };
        let Some(node) = node else {
            return reply.error(Errno::ENOENT);
        };
        if let Some(m) = memo {
            let a = self.shared.answer(ino.0, &m.value, m.at);
            return reply.attr(&a.attr_ttl, &a.attr);
        }
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            match s.tree.attr(&node).await {
                Ok(Some(a)) => {
                    let a = s.answer(ino.0, &a, Instant::now());
                    reply.attr(&a.attr_ttl, &a.attr);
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
                    let list = Seen {
                        at: Instant::now(),
                        value: Arc::from(list),
                    };
                    let fh = {
                        let mut st = s.state();
                        st.inodes.set_listing(ino.0, list.clone());
                        st.dirs.insert(list)
                    };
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
        let Some((list, up)) = self.snapshot(ino, fh) else {
            return reply.error(Errno::EBADF);
        };
        for i in first(offset)..list.value.len() + 2 {
            let (child, kind, name) = match i {
                0 => (ino.0, FileType::Directory, "."),
                1 => (up, FileType::Directory, ".."),
                _ => {
                    let e = &list.value[i - 2];
                    let child = self.shared.state().inodes.ino(e.node.clone());
                    (child, file_type(e.attr.kind), e.name.as_str())
                }
            };
            if reply.add(INodeNo(child), i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    /// Like `readdir`, with attributes. The kernel takes a reference to every entry it
    /// receives except `.` and `..`, and ignores their attributes.
    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let Some((list, up)) = self.snapshot(ino, fh) else {
            return reply.error(Errno::EBADF);
        };
        let dir = Attr {
            kind: Kind::Dir,
            size: None,
            time: self.shared.mounted,
        };
        for i in first(offset)..list.value.len() + 2 {
            let off = i as u64 + 1;
            let full = match i {
                0 | 1 => {
                    let (n, name) = if i == 0 { (ino.0, ".") } else { (up, "..") };
                    let attr = self.shared.file_attr(n, &dir, None);
                    reply.add(INodeNo(n), off, name, &Duration::ZERO, &attr, Generation(0))
                }
                _ => {
                    let e = &list.value[i - 2];
                    let child = self.shared.state().inodes.lookup(e.node.clone());
                    let a = self.shared.answer(child, &e.attr, list.at);
                    let full = reply.add(
                        INodeNo(child),
                        off,
                        &e.name,
                        &a.attr_ttl,
                        &a.attr,
                        Generation(0),
                    );
                    if full {
                        self.shared.state().inodes.forget(child, 1);
                    }
                    full
                }
            };
            if full {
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
