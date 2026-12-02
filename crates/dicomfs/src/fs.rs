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
//!
//! An `open` of an instance can start fetching the next instances of its directory into the
//! memory cache, in the order of the listing the kernel last read; [`crate::ahead`] decides
//! which, and a semaphore bounds the fetches at once.
//!
//! Only the entries of `upload/` change, and only through this mount; they are writable by
//! the owner (0700 and 0600). They have validity 0 and are never remembered, so a change
//! shows at once. Every change elsewhere fails with `EROFS`, and a move between `upload/`
//! and another view with `EXDEV`. The files of `upload/` open with direct I/O, and their
//! handles read and write the spool of [`crate::writes`].
//!
//! `flush` and `fsync` answer every handle: the kernel stops sending them to a filesystem
//! that answers `ENOSYS` once, and a close in `upload/` stores through `flush`.

use std::{
    collections::HashMap,
    ffi::OsStr,
    io,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use dicomfs_cache::CachedBackend;
use dicomfs_core::{BackendError, Blob, InstanceKey};
use dicomfs_vfs::{Attr, Entry, Kind, Node, Tree};
use fuser::{
    BsdFileFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, Notifier, OpenAccMode, OpenFlags, Owner,
    RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use nix::libc::{O_APPEND, O_TRUNC};
use tokio::{runtime::Handle, sync::Semaphore};

use crate::{
    ahead::Ahead,
    errno::{errno, refused},
    inodes::{Inodes, Pages, ROOT, Seen},
    writes::Writes,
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
    /// The stores of `upload/`, when it is shown.
    pub(crate) writes: Option<Writes>,
    /// Read-ahead across the files of a directory, when it is on.
    pub(crate) prefetch: Option<Prefetch>,
}

/// Read-ahead of up to `window` files through `cache`; see [`crate::ahead`].
#[derive(Debug)]
pub(crate) struct Prefetch {
    pub(crate) cache: Arc<CachedBackend>,
    pub(crate) window: usize,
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
    writes: Option<Writes>,
    /// The cache that fetches ahead, and a permit for each fetch at once.
    prefetch: Option<(Arc<CachedBackend>, Arc<Semaphore>)>,
}

type Listing = Seen<Arc<[Entry]>>;

#[derive(Debug)]
struct State {
    inodes: Inodes,
    dirs: Handles<Listing>,
    files: Handles<Open>,
    ahead: Ahead,
}

/// What an open file handle reads.
#[derive(Debug, Clone)]
enum Open {
    /// The content fetched at open.
    Data(Blob),
    /// A file of `upload/`, through its spool. Writes with `append` go to the end.
    Upload { write: bool, append: bool },
}

/// Open handles: directory snapshots and files.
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
        let window = s.prefetch.as_ref().map_or(0, |p| p.window);
        let shared = Shared {
            tree,
            state: Mutex::new(State {
                inodes: Inodes::new(s.max_idle, s.kernel_ttl),
                dirs: Handles::new(),
                files: Handles::new(),
                ahead: Ahead::new(window),
            }),
            notifier: s.notifier,
            owner: s.owner,
            mounted: s.mounted,
            writes: s.writes,
            prefetch: s
                .prefetch
                .filter(|p| p.window > 0)
                .map(|p| (p.cache, Arc::new(Semaphore::new(p.window)))),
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

    /// Starts fetching the instances after `node` in its directory, when the opens there
    /// follow the order of the remembered listing. Failures only cost the head start.
    fn read_ahead(&self, node: &Node) {
        let Some((cache, permits)) = self.shared.prefetch.clone() else {
            return;
        };
        let Some(dir) = self.shared.tree.parent(node) else {
            return;
        };
        let (ino, keys) = {
            let mut st = self.shared.state();
            let Some((ino, list)) = st.inodes.remembered(&dir) else {
                return;
            };
            let hint = st.ahead.hint(ino);
            let Some(i) = position(&list, node, hint) else {
                return;
            };
            let next = st.ahead.open(ino, i, list.len());
            (ino, instances(&list[next]))
        };
        for key in keys {
            let (s, cache, permits) = (Arc::clone(&self.shared), cache.clone(), permits.clone());
            self.spawn(async move {
                let Ok(_permit) = permits.acquire_owned().await else {
                    return;
                };
                match cache.prefetch(&key).await {
                    Ok(true) => {}
                    Ok(false) => s.state().ahead.stop(ino),
                    Err(e) => tracing::debug!(dir = ino, error = %e, "a read-ahead failed"),
                }
            });
        }
    }

    /// The snapshot behind a directory handle and the inode of the directory's parent.
    fn snapshot(&self, ino: INodeNo, fh: FileHandle) -> Option<(Listing, u64)> {
        let (list, node) = {
            let st = self.shared.state();
            (
                st.dirs.open.get(&fh.0)?.clone(),
                st.inodes.node(ino.0)?.clone(),
            )
        };
        let up = self.shared.tree.parent(&node);
        let up = up.map_or(ROOT, |p| self.shared.state().inodes.ino(p));
        Some((list, up))
    }

    /// The directory of `ino` and `name` as text, for a change in that directory.
    fn place<'a>(&self, ino: INodeNo, name: &'a OsStr) -> Result<(Node, &'a str), Errno> {
        let dir = self.node(ino).ok_or(Errno::ENOENT)?;
        match name.to_str() {
            Some(n) => Ok((dir, n)),
            None if volatile(&dir) => Err(Errno::EINVAL),
            None => Err(Errno::EROFS),
        }
    }

    /// Refuses a kind of node that `upload/` does not hold.
    fn foreign(&self, parent: INodeNo, reply: ReplyEntry) {
        match self.node(parent) {
            Some(dir) if volatile(&dir) => reply.error(Errno::EPERM),
            Some(_) => reply.error(Errno::EROFS),
            None => reply.error(Errno::ENOENT),
        }
    }

    /// Stores the file of an `upload/` handle with write access. Other handles have nothing
    /// to store.
    fn store(&self, ino: INodeNo, fh: FileHandle, reply: ReplyEmpty) {
        let (Some(Open::Upload { write: true, .. }), Some(node)) =
            (self.handle(fh), self.node(ino))
        else {
            return reply.ok();
        };
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            let done = match s.writes() {
                Ok(w) => w.flush(ino.0, &node).await,
                Err(e) => Err(e),
            };
            empty(done, reply);
        });
    }

    fn handle(&self, fh: FileHandle) -> Option<Open> {
        self.shared.state().files.open.get(&fh.0).cloned()
    }

    /// Opens a file of `upload/`. `O_TRUNC` empties it before the reply.
    fn open_upload(&self, ino: INodeNo, node: Node, flags: OpenFlags, reply: ReplyOpen) {
        let Ok(w) = self.shared.writes() else {
            return reply.error(Errno::EROFS);
        };
        let write = flags.acc_mode() != OpenAccMode::O_RDONLY;
        let append = flags.0 & O_APPEND != 0;
        w.attach(ino.0, None);
        let fh = FileHandle(
            self.shared
                .state()
                .files
                .insert(Open::Upload { write, append }),
        );
        if !(write && flags.0 & O_TRUNC != 0) {
            return reply.opened(fh, FopenFlags::FOPEN_DIRECT_IO);
        }
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            let Ok(w) = s.writes() else {
                return reply.error(Errno::EROFS);
            };
            match w.resize(ino.0, &node, 0).await {
                Ok(()) => {
                    s.state().inodes.set_size(ino.0, 0);
                    reply.opened(fh, FopenFlags::FOPEN_DIRECT_IO);
                }
                Err(e) => {
                    s.state().files.open.remove(&fh.0);
                    let _ = w.close(ino.0, &node).await;
                    reply.error(e);
                }
            }
        });
    }
}

/// Whether a node can change through this mount: `upload/` and its entries. The adapter
/// never remembers their attributes or listings.
/// The position of `node` in `list`, checked first at `hint`.
fn position(list: &[Entry], node: &Node, hint: Option<usize>) -> Option<usize> {
    hint.filter(|&h| list.get(h).is_some_and(|e| e.node == *node))
        .or_else(|| list.iter().position(|e| e.node == *node))
}

/// The instance files of `entries`.
fn instances(entries: &[Entry]) -> Vec<InstanceKey> {
    entries
        .iter()
        .filter_map(|e| match &e.node {
            Node::Instance(_, k) => Some(k.clone()),
            _ => None,
        })
        .collect()
}

fn volatile(n: &Node) -> bool {
    matches!(n, Node::Upload(_))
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
            if st.inodes.node(ino).is_some_and(volatile) {
                return Answer {
                    attr_ttl: Duration::ZERO,
                    entry_ttl: Duration::ZERO,
                    attr: self.file_attr(ino, a, st.inodes.size(ino), true),
                };
            }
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
            attr: self.file_attr(ino, &a, size, false),
        }
    }

    fn file_attr(&self, ino: u64, a: &Attr, size: Option<u64>, writable: bool) -> FileAttr {
        let (kind, perm, nlink) = match (a.kind, writable) {
            (Kind::Dir, false) => (FileType::Directory, 0o500, 2),
            (Kind::Dir, true) => (FileType::Directory, 0o700, 2),
            (Kind::File, false) => (FileType::RegularFile, 0o400, 1),
            (Kind::File, true) => (FileType::RegularFile, 0o600, 1),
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

    fn writes(&self) -> Result<&Writes, Errno> {
        self.writes.as_ref().ok_or(Errno::EROFS)
    }

    /// Replies with the current attributes of `node`.
    async fn reply_attr(&self, ino: INodeNo, node: &Node, reply: ReplyAttr) {
        match self.tree.attr(node).await {
            Ok(Some(a)) => {
                let a = self.answer(ino.0, &a, Instant::now());
                reply.attr(&a.attr_ttl, &a.attr);
            }
            Ok(None) => reply.error(Errno::ENOENT),
            Err(e) => reply.error(Shared::failed("getattr", &e)),
        }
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
        if self.shared.writes.is_some()
            && config
                .add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC)
                .is_err()
        {
            tracing::info!("the kernel refused ATOMIC_O_TRUNC; it truncates through setattr");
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
        self.spawn(async move { s.reply_attr(ino, &node, reply).await });
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let Some(node) = self.node(ino) else {
            return reply.error(Errno::ENOENT);
        };
        if flags.acc_mode() != OpenAccMode::O_RDONLY && !volatile(&node) {
            return reply.error(Errno::EROFS);
        }
        match self.shared.tree.kind(&node) {
            Some(Kind::File) => {}
            Some(Kind::Dir) => return reply.error(Errno::EISDIR),
            None => return reply.error(Errno::ENOENT),
        }
        if volatile(&node) {
            return self.open_upload(ino, node, flags, reply);
        }
        let Some(content) = self.shared.tree.file(&node) else {
            return reply.error(Errno::ENOENT);
        };
        self.read_ahead(&node);
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            let data = match s.tree.blob(&content).await {
                Ok(d) => d,
                Err(e) => return reply.error(Shared::failed("open", &e)),
            };
            let (pages, fh) = {
                let mut st = s.state();
                let pages = st.inodes.open(ino.0, &data);
                (pages, st.files.insert(Open::Data(data)))
            };
            match pages {
                Pages::Kept => reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE),
                Pages::Sized => reply.opened(FileHandle(fh), FopenFlags::empty()),
                Pages::Stale => {
                    reply.opened(FileHandle(fh), FopenFlags::FOPEN_DIRECT_IO);
                    s.invalidate(ino.0);
                }
            }
        });
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let open = {
            let mut st = self.shared.state();
            let open = st.files.open.get(&fh.0).cloned();
            if let Some(Open::Data(d)) = &open {
                st.inodes.read(ino.0, d);
            }
            open
        };
        let data = match open {
            Some(Open::Data(d)) => d,
            Some(Open::Upload { .. }) => {
                let Some(node) = self.node(ino) else {
                    return reply.error(Errno::ENOENT);
                };
                let s = Arc::clone(&self.shared);
                return self.spawn(async move {
                    let read = match s.writes() {
                        Ok(w) => w.read(ino.0, &node, offset, size).await,
                        Err(e) => Err(e),
                    };
                    match read {
                        Ok((data, len)) => {
                            s.state().inodes.set_size(ino.0, len);
                            reply.data(&data);
                        }
                        Err(e) => reply.error(e),
                    }
                });
            }
            None => return reply.error(Errno::EBADF),
        };
        let start = usize::try_from(offset).map_or(data.len(), |o| o.min(data.len()));
        let end =
            usize::try_from(size).map_or(data.len(), |n| start.saturating_add(n).min(data.len()));
        reply.data(&data[start..end]);
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let Some(Open::Upload {
            write: true,
            append,
        }) = self.handle(fh)
        else {
            return reply.error(Errno::EBADF);
        };
        let Some(node) = self.node(ino) else {
            return reply.error(Errno::ENOENT);
        };
        let data = data.to_vec();
        let at = (!append).then_some(offset);
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            let written = match s.writes() {
                Ok(w) => w.write(ino.0, &node, at, &data).await,
                Err(e) => Err(e),
            };
            match written {
                Ok(len) => {
                    s.state().inodes.set_size(ino.0, len);
                    reply.written(u32::try_from(data.len()).unwrap_or(u32::MAX));
                }
                Err(e) => reply.error(e),
            }
        });
    }

    /// Stores a changed file of `upload/` when a handle with write access closes; the store
    /// error reaches `close`.
    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        self.store(ino, fh, reply);
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.store(ino, fh, reply);
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let open = self.shared.state().files.open.remove(&fh.0);
        let (Some(Open::Upload { .. }), Some(node)) = (open, self.node(ino)) else {
            return reply.ok();
        };
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            if let Ok(w) = s.writes() {
                let _ = w.close(ino.0, &node).await;
            }
            reply.ok();
        });
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let (dir, name) = match self.place(parent, name) {
            Ok(p) => p,
            Err(e) => return reply.error(e),
        };
        let w = match self.shared.writes() {
            Ok(w) => w,
            Err(e) => return reply.error(e),
        };
        let spool = match w.blank() {
            Ok(f) => f,
            Err(e) => return reply.error(e),
        };
        let e = match self.shared.tree.create(&dir, name) {
            Ok(e) => e,
            Err(e) => return reply.error(refused(e)),
        };
        let flags = OpenFlags(flags);
        let open = Open::Upload {
            write: flags.acc_mode() != OpenAccMode::O_RDONLY,
            append: flags.0 & O_APPEND != 0,
        };
        let (ino, fh) = {
            let mut st = self.shared.state();
            let ino = st.inodes.lookup(e.node.clone());
            st.inodes.set_size(ino, 0);
            (ino, st.files.insert(open))
        };
        w.attach(ino, Some(spool));
        let a = self.shared.answer(ino, &e.attr, Instant::now());
        reply.created(
            &a.entry_ttl,
            &a.attr,
            Generation(0),
            FileHandle(fh),
            FopenFlags::FOPEN_DIRECT_IO,
        );
    }

    /// Changes the size of a file of `upload/`. Times, mode and owner do not change, and
    /// the call succeeds, as copy tools need.
    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let Some(node) = self.node(ino) else {
            return reply.error(Errno::ENOENT);
        };
        if !volatile(&node) {
            return reply.error(Errno::EROFS);
        }
        let size = match (size, self.shared.tree.kind(&node)) {
            (_, None) => return reply.error(Errno::ENOENT),
            (Some(_), Some(Kind::Dir)) => return reply.error(Errno::EISDIR),
            (size, _) => size,
        };
        let s = Arc::clone(&self.shared);
        self.spawn(async move {
            if let Some(n) = size {
                let done = match s.writes() {
                    Ok(w) => w.truncate(ino.0, &node, n).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = done {
                    return reply.error(e);
                }
                s.state().inodes.set_size(ino.0, n);
            }
            s.reply_attr(ino, &node, reply).await;
        });
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let Some(node) = self.node(ino) else {
            return reply.error(Errno::ENOENT);
        };
        match self.shared.tree.kind(&node) {
            Some(Kind::Dir) => {}
            Some(Kind::File) => return reply.error(Errno::ENOTDIR),
            None => return reply.error(Errno::ENOENT),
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
                        if !volatile(&node) {
                            st.inodes.set_listing(ino.0, list.clone());
                        }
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
                    let attr = self.shared.file_attr(n, &dir, None, false);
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

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        match self.place(parent, name) {
            Ok((dir, name)) => match self.shared.tree.mkdir(&dir, name) {
                Ok(e) => self.shared.entry(&e, Instant::now(), reply),
                Err(e) => reply.error(refused(e)),
            },
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let done = self
            .place(parent, name)
            .and_then(|(dir, name)| self.shared.tree.rmdir(&dir, name).map_err(refused));
        empty(done, reply);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let done = self
            .place(parent, name)
            .and_then(|(dir, name)| self.shared.tree.unlink(&dir, name).map_err(refused));
        empty(done, reply);
    }

    /// Moves an entry within `upload/`. `RENAME_NOREPLACE` keeps an existing target; any
    /// other flag fails with `EINVAL`.
    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            return reply.error(Errno::EINVAL);
        }
        let noreplace = flags.contains(RenameFlags::RENAME_NOREPLACE);
        let done = self.place(parent, name).and_then(|(dir, name)| {
            let (to, to_name) = self.place(newparent, newname)?;
            let t = &self.shared.tree;
            t.rename(&dir, name, &to, to_name, noreplace)
                .map_err(refused)
        });
        empty(done, reply);
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        self.foreign(parent, reply);
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        _link_name: &OsStr,
        _target: &Path,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        self.foreign(parent, reply);
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        self.foreign(newparent, reply);
    }
}

fn empty(done: Result<(), Errno>, reply: ReplyEmpty) {
    match done {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
    }
}
