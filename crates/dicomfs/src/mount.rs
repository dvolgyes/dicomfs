//! Mounting and unmounting.

use std::{
    io,
    path::Path,
    sync::{Arc, OnceLock},
    thread,
    time::Duration,
};

use dicomfs_cache::{CachedBackend, Disk, DiskOptions, Policy};
use dicomfs_core::{Backend, Clock};
use dicomfs_vfs::{Options, Tree};
use fuser::{Config, MountOption, Session, SessionUnmounter};
use tokio::{runtime::Handle, sync::oneshot};

use crate::{
    fs::{Fs, Prefetch, Setup},
    limit::Limited,
    writes::{Uploading, Writes},
};

/// Settings of one mount.
#[derive(Debug, Clone)]
pub struct Settings {
    pub tree: Options,
    /// How long the kernel keeps names and attributes, except those of files of unknown size.
    pub kernel_ttl: Duration,
    /// Most inode numbers kept for nodes the kernel holds no reference to.
    pub max_idle: usize,
    pub cache: Policy,
    /// The disk tier of the cache, if any.
    pub disk: Option<DiskOptions>,
    /// Clock of the cache validity periods.
    pub clock: Arc<dyn Clock>,
    /// Shows `upload/`, whose files are stored as given here. Without it the mount is
    /// read-only.
    pub upload: Option<Uploading>,
    /// Most files of a directory fetched ahead of a reader that opens them in order; 0 turns
    /// read-ahead off.
    pub read_ahead: usize,
    /// Most bytes of one instance from the server; a larger one fails with `EFBIG`.
    pub max_instance: u64,
}

/// A mounted filesystem. Dropping it unmounts.
#[derive(Debug)]
pub struct Mount {
    unmounter: SessionUnmounter,
    session: Option<thread::JoinHandle<io::Result<()>>>,
    ended: Option<oneshot::Receiver<()>>,
}

/// Mounts the tree over `backend` at `at`, with a memory cache and an optional disk
/// cache between them. The kernel refuses every change unless `upload/` is shown.
/// Backend calls run on `rt`.
///
/// Fails when the kernel does not support parallel directory operations, because without them
/// one slow lookup blocks every other lookup in its directory, and when the disk cache
/// directory or the upload spool directory is not private to the user.
pub fn mount(
    backend: Arc<dyn Backend>,
    at: &Path,
    settings: Settings,
    rt: Handle,
) -> io::Result<Mount> {
    let disk = match &settings.disk {
        Some(o) => Some(Disk::open(o, backend.id())?),
        None => None,
    };
    let limited = Arc::new(Limited::new(backend, settings.max_instance));
    let mut cached = CachedBackend::new(limited, settings.cache, settings.clock);
    if let Some(d) = disk {
        cached = cached.with_disk(d);
    }
    let cached = Arc::new(cached);
    let mounted = settings.tree.mounted;
    let mut tree = Tree::new(Arc::clone(&cached) as Arc<dyn Backend>, settings.tree);
    let upload = settings.upload.is_some();
    let writes = match settings.upload {
        Some(u) => {
            tree = tree.with_uploads();
            Some(Writes::new(u, tree.clone(), Arc::clone(&cached))?)
        }
        None => None,
    };
    let prefetch = (settings.read_ahead > 0).then_some(Prefetch {
        cache: cached,
        window: settings.read_ahead,
    });
    let notifier = Arc::new(OnceLock::new());
    let setup = Setup {
        rt,
        notifier: Arc::clone(&notifier),
        owner: (
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        ),
        kernel_ttl: settings.kernel_ttl,
        max_idle: settings.max_idle,
        mounted,
        writes,
        prefetch,
    };
    let fs = Fs::new(tree, setup);
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("dicomfs".into()),
        MountOption::Subtype("dicomfs".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
    ];
    if !upload {
        config.mount_options.push(MountOption::RO);
    }
    config.n_threads = Some(1);
    let mut session = Session::new(fs, at, &config)?;
    let _ = notifier.set(session.notifier());
    let unmounter = session.unmount_callable();
    let (done, ended) = oneshot::channel();
    let session = thread::Builder::new()
        .name("dicomfs-fuse".into())
        .spawn(move || {
            let r = session.run();
            let _ = done.send(());
            r
        })?;
    Ok(Mount {
        unmounter,
        session: Some(session),
        ended: Some(ended),
    })
}

impl Mount {
    /// Completes when the session ends without [`Mount::unmount`], for example after
    /// `fusermount3 -u`.
    pub async fn ended(&mut self) {
        if let Some(rx) = &mut self.ended {
            let _ = rx.await;
            self.ended = None;
        }
    }

    /// Unmounts and waits for the session to end. Fails while a file is in use.
    pub fn unmount(mut self) -> io::Result<()> {
        self.stop()
    }

    fn stop(&mut self) -> io::Result<()> {
        if self.session.is_none() {
            return Ok(());
        }
        self.unmounter.unmount()?;
        match self.session.take() {
            Some(t) => t
                .join()
                .map_err(|_| io::Error::other("the FUSE session thread panicked"))?,
            None => Ok(()),
        }
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if let Err(e) = self.stop() {
            tracing::error!(error = %e, "unmount failed");
        }
    }
}
