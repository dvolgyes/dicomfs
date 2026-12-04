//! End-to-end tests through a real kernel mount over the fake backend.
//!
//! Each test mounts its own filesystem. Without `/dev/fuse` the tests pass after printing
//! `SKIPPED` to stderr.

#![allow(clippy::missing_panics_doc)]

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime},
};

use dicomfs::domain::{BackendError, InstanceKey, UploadError};
use dicomfs::testkit::{Archive, FakeBackend, FakeClock, Op, fixture};
use dicomfs::vfs::{
    Options, TRUNCATED,
    yaml::{Bulk, Yaml},
};
use dicomfs::{DiskOptions, Mount, Policy, Settings, Uploading};
use jiff::tz::TimeZone;
use nix::errno::Errno;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use tempfile::TempDir;

struct Mounted {
    mount: Option<Mount>,
    backend: Arc<FakeBackend>,
    clock: Arc<FakeClock>,
    rt: tokio::runtime::Runtime,
    dir: TempDir,
    yaml: Option<Yaml>,
    upload: bool,
    spool: TempDir,
    max_bytes: u64,
    verify: bool,
    read_ahead: usize,
    max_instance: u64,
}

/// Mounts with listings that expire at once, so that the backend sees every listing request
/// of the filesystem.
fn mounted(limit: usize) -> Option<Mounted> {
    let zero = Duration::ZERO;
    let cache = Policy {
        global_ttl: zero,
        active_ttl: zero,
        quiet_ttl: zero,
        ..Policy::default()
    };
    mounted_with(limit, cache)
}

/// Longer than the kernel TTL of the test mounts, so that the next request reaches the cache.
const KERNEL_EXPIRY: Duration = Duration::from_millis(1200);

fn mounted_with(limit: usize, cache: Policy) -> Option<Mounted> {
    mounted_on(limit, cache, None)
}

#[allow(clippy::print_stderr)]
fn mounted_on(limit: usize, cache: Policy, disk: Option<DiskOptions>) -> Option<Mounted> {
    if !Path::new("/dev/fuse").exists() {
        eprintln!("SKIPPED: /dev/fuse is missing");
        return None;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut m = Mounted {
        mount: None,
        backend: Arc::new(FakeBackend::new(Archive::standard())),
        clock: Arc::new(FakeClock::default()),
        rt,
        dir: tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("mount point"),
        yaml: None,
        upload: false,
        spool: tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .expect("spool"),
        max_bytes: 1 << 30,
        verify: false,
        read_ahead: 0,
        max_instance: 4096 << 20,
    };
    m.start(limit, cache, disk);
    Some(m)
}

impl Mounted {
    /// Mounts again over the same backend and clock, after an unmount if mounted.
    fn start(&mut self, limit: usize, cache: Policy, disk: Option<DiskOptions>) {
        if let Some(old) = self.mount.take() {
            old.unmount().expect("unmount");
        }
        let settings = Settings {
            tree: Options {
                limit,
                years: 2023..=2024,
                tz: TimeZone::UTC,
                mounted: SystemTime::now(),
                yaml: self.yaml,
            },
            kernel_ttl: Duration::from_secs(1),
            max_idle: 1000,
            cache,
            disk,
            clock: self.clock.clone(),
            upload: self.upload.then(|| Uploading {
                to: self.backend.clone(),
                spool: self.spool.path().to_owned(),
                max_bytes: self.max_bytes,
                concurrency: 2,
                verify: self.verify,
            }),
            read_ahead: self.read_ahead,
            max_instance: self.max_instance,
        };
        let backend = self.backend.clone();
        let mount = dicomfs::mount(backend, self.dir.path(), settings, self.rt.handle().clone())
            .expect("mount");
        self.mount = Some(mount);
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn file(&self, k: &InstanceKey) -> PathBuf {
        self.path(&format!(
            "studies/{}/{}/{}.dcm",
            k.study, k.series, k.instance
        ))
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name().into_string().expect("UTF-8"))
        .collect();
    out.sort();
    out
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).expect("read_dir") {
        let p = e.expect("entry").path();
        if p.is_dir() {
            out.extend(files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn errno(r: io::Result<impl Sized>) -> Option<Errno> {
    r.err().and_then(|e| e.raw_os_error()).map(Errno::from_raw)
}

fn first_key() -> InstanceKey {
    Archive::standard().keys()[0].clone()
}

#[test]
fn every_instance_reads_back_byte_for_byte() {
    let Some(m) = mounted(100) else { return };
    let a = Archive::standard();
    for k in a.keys() {
        let data = fs::read(m.file(&k)).expect("read");
        assert_eq!(data, *a.content(&k).expect("content"), "{k:?}");
    }
}

/// Whether `dates/` shows the instance: study 4 has a partial date, and study 5 is from 1965,
/// before the mounted years.
fn in_dates(k: &InstanceKey) -> bool {
    ![4, 5]
        .map(fixture::study_uid)
        .contains(&k.study.as_str().to_owned())
}

#[test]
fn every_view_reaches_every_instance() {
    let Some(m) = mounted(100) else { return };
    assert_eq!(
        names(m.dir.path()),
        ["dates", "patients", "query", "studies"]
    );
    let a = Archive::standard();
    for view in ["patients", "studies", "dates"] {
        let mut found: Vec<Vec<u8>> = files(&m.path(view))
            .iter()
            .map(|p| fs::read(p).expect("read"))
            .collect();
        let mut expected: Vec<Vec<u8>> = a
            .keys()
            .iter()
            .filter(|k| view != "dates" || in_dates(k))
            .map(|k| a.content(k).expect("content").to_vec())
            .collect();
        found.sort();
        expected.sort();
        assert_eq!(found, expected, "{view}");
    }
}

#[test]
fn the_size_is_known_after_the_first_open() {
    let Some(m) = mounted(100) else { return };
    let p = m.file(&first_key());
    assert_eq!(fs::metadata(&p).expect("stat").len(), 0);
    let data = fs::read(&p).expect("read");
    assert_ne!(data.len(), 0);
    assert_eq!(fs::metadata(&p).expect("stat").len(), data.len() as u64);
}

#[test]
fn changed_server_content_shows_when_the_cache_does_not_hold_it() {
    let cache = Policy {
        memory_max_item: 0,
        ..Policy::default()
    };
    let Some(m) = mounted_with(100, cache) else {
        return;
    };
    let key = first_key();
    let p = m.file(&key);
    let old = fs::read(&p).expect("read");
    assert_eq!(fs::read(&p).expect("read"), old);
    let mut new = old.clone();
    *new.last_mut().expect("content") ^= 0xff;
    let stored = new.clone();
    m.backend.update(|a| {
        a.insert(stored).expect("insert");
    });
    assert_eq!(fs::read(&p).expect("read"), new);
}

#[test]
fn only_the_owner_can_read() {
    let Some(m) = mounted(100) else { return };
    let uid = nix::unistd::getuid().as_raw();
    for (p, mode) in [
        (m.path(""), 0o500),
        (m.path("studies"), 0o500),
        (m.file(&first_key()), 0o400),
    ] {
        let md = fs::metadata(&p).expect("stat");
        assert_eq!(md.permissions().mode() & 0o7777, mode, "{p:?}");
        assert_eq!(md.uid(), uid);
    }
}

#[test]
fn writes_are_refused() {
    let Some(m) = mounted(100) else { return };
    let existing = m.file(&first_key());
    assert_eq!(errno(fs::File::create(m.path("new"))), Some(Errno::EROFS));
    assert_eq!(errno(fs::create_dir(m.path("dir"))), Some(Errno::EROFS));
    assert_eq!(errno(fs::remove_file(&existing)), Some(Errno::EROFS));
    let rw = fs::OpenOptions::new().append(true).open(&existing);
    assert_eq!(errno(rw), Some(Errno::EROFS));
}

#[test]
fn backend_errors_reach_the_caller() {
    let Some(m) = mounted(100) else { return };
    let file = m.file(&first_key());
    fs::metadata(&file).expect("stat");
    m.backend
        .set_failure(Op::Fetch, Some(|| BackendError::Unauthorized));
    assert_eq!(errno(fs::read(&file)), Some(Errno::EACCES));
    m.backend
        .set_failure(Op::Patients, Some(|| BackendError::Timeout));
    assert_eq!(
        errno(fs::read_dir(m.path("patients"))),
        Some(Errno::ETIMEDOUT)
    );
    m.backend.set_failure(
        Op::Studies,
        Some(|| BackendError::Unavailable("down".into())),
    );
    let study = m.path(&format!("studies/{}", fixture::study_uid(5)));
    assert_eq!(errno(fs::metadata(study)), Some(Errno::EIO));
}

#[test]
fn a_truncated_listing_shows_an_empty_marker() {
    let Some(m) = mounted(2) else { return };
    let marker = m.path(&format!("studies/{TRUNCATED}"));
    assert!(names(&m.path("studies")).contains(&TRUNCATED.to_owned()));
    assert_eq!(fs::read(&marker).expect("read"), b"");
}

/// Lists `dir` and stats every entry, as `ls -l` does.
fn long_listing(dir: &Path) {
    for e in fs::read_dir(dir).expect("read_dir") {
        fs::symlink_metadata(e.expect("entry").path()).expect("stat");
    }
}

fn calls(b: &FakeBackend) -> usize {
    [
        Op::Patients,
        Op::Studies,
        Op::Series,
        Op::Instances,
        Op::Fetch,
        Op::Store,
    ]
    .into_iter()
    .map(|op| b.calls(op))
    .sum()
}

#[test]
fn a_long_listing_costs_no_more_than_a_short_one() {
    let Some(m) = mounted(100) else { return };
    let dirs = [
        m.path("studies"),
        m.file(&first_key()).parent().expect("series").to_owned(),
    ];
    for d in &dirs {
        long_listing(d);
    }
    let start = calls(&m.backend);
    for d in &dirs {
        names(d);
    }
    let short = calls(&m.backend) - start;
    for d in &dirs {
        long_listing(d);
    }
    let long = calls(&m.backend) - start - short;
    assert_ne!(short, 0);
    assert_eq!(long, short, "stats after a listing asked the backend");
}

#[test]
fn remembered_attributes_expire_with_the_kernel_ttl() {
    let Some(m) = mounted(100) else { return };
    let file = m.file(&first_key());
    long_listing(file.parent().expect("series"));
    let before = m.backend.calls(Op::Instances);
    fs::metadata(&file).expect("stat");
    assert_eq!(m.backend.calls(Op::Instances), before);
    thread::sleep(KERNEL_EXPIRY);
    fs::metadata(&file).expect("stat");
    assert_eq!(m.backend.calls(Op::Instances), before + 1);
}

#[test]
fn lookups_run_in_parallel() {
    let Some(m) = mounted(100) else { return };
    m.backend
        .set_latency(Op::Studies, Duration::from_millis(500));
    let start = Instant::now();
    thread::scope(|s| {
        for i in 0..16 {
            let p = m.path(&format!("studies/2.25.{}", 9000 + i));
            s.spawn(move || assert_eq!(errno(fs::metadata(p)), Some(Errno::ENOENT)));
        }
    });
    let took = start.elapsed();
    assert!(
        took < Duration::from_millis(1500),
        "16 lookups took {took:?}"
    );
    assert_eq!(m.backend.calls(Op::Studies), 16);
}

#[test]
fn a_slow_open_does_not_delay_a_listing() {
    let Some(m) = mounted(100) else { return };
    let file = m.file(&first_key());
    let dir = file.parent().expect("series directory").to_owned();
    fs::metadata(&file).expect("stat");
    m.backend.set_latency(Op::Fetch, Duration::from_secs(3));
    thread::scope(|s| {
        let reader = s.spawn(|| {
            let start = Instant::now();
            fs::read(&file).expect("read");
            start.elapsed()
        });
        thread::sleep(Duration::from_millis(200));
        let start = Instant::now();
        assert_ne!(names(&dir).len(), 0);
        let listing = start.elapsed();
        assert!(listing < Duration::from_secs(1), "listing took {listing:?}");
        let read = reader.join().expect("reader");
        assert!(read >= Duration::from_secs(3), "read took {read:?}");
    });
}

#[test]
fn standard_tools_copy_the_full_content() {
    let Some(m) = mounted(100) else { return };
    let out = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("output");
    let tar = out.path().join("studies.tar");
    let ok = Command::new("tar")
        .arg("-cf")
        .arg(&tar)
        .arg("-C")
        .arg(m.dir.path())
        .arg("studies")
        .status()
        .expect("tar");
    assert!(ok.success());
    let ok = Command::new("tar")
        .arg("-xf")
        .arg(&tar)
        .arg("-C")
        .arg(out.path())
        .status()
        .expect("tar");
    assert!(ok.success());
    let ok = Command::new("cp")
        .arg("-r")
        .arg(m.path("patients"))
        .arg(out.path())
        .status()
        .expect("cp");
    assert!(ok.success());
    let a = Archive::standard();
    for k in a.keys() {
        let rel = format!("studies/{}/{}/{}.dcm", k.study, k.series, k.instance);
        let data = fs::read(out.path().join(rel)).expect("extracted file");
        assert_eq!(data, *a.content(&k).expect("content"));
    }
    let copied = files(&out.path().join("patients"));
    assert_eq!(copied.len(), a.keys().len());
    assert!(
        copied
            .iter()
            .all(|p| fs::metadata(p).expect("stat").len() > 0)
    );
}

#[test]
fn unmount_leaves_an_empty_directory() {
    let Some(mut m) = mounted(100) else { return };
    fs::read(m.file(&first_key())).expect("read");
    m.mount.take().expect("mounted").unmount().expect("unmount");
    assert_eq!(names(m.dir.path()), Vec::<String>::new());
}

/// Lists and stats the tree below `dir`, as `ls -lR` does.
fn walk(dir: &Path) {
    for e in fs::read_dir(dir).expect("read_dir") {
        let p = e.expect("entry").path();
        if fs::symlink_metadata(&p).expect("stat").is_dir() {
            walk(&p);
        }
    }
}

/// An instance whose series has another instance, so that deleting it keeps the series.
fn shared_key() -> InstanceKey {
    let a = Archive::standard();
    a.keys()
        .into_iter()
        .find(|k| a.instances(&k.study, &k.series).len() >= 2)
        .expect("the fixture has a series of two instances")
}

#[test]
fn a_repeated_tree_walk_is_answered_from_the_cache() {
    let Some(m) = mounted_with(100, Policy::default()) else {
        return;
    };
    let studies = m.path("studies");
    walk(&studies);
    let first = calls(&m.backend);
    thread::sleep(KERNEL_EXPIRY);
    walk(&studies);
    assert_eq!(calls(&m.backend), first);
    m.clock.advance(Duration::from_mins(2));
    thread::sleep(KERNEL_EXPIRY);
    walk(&studies);
    assert!(calls(&m.backend) > first);
}

#[test]
fn a_deletion_shows_once_the_active_ttl_has_passed() {
    let Some(m) = mounted_with(100, Policy::default()) else {
        return;
    };
    let key = shared_key();
    let dir = m.file(&key).parent().expect("series").to_owned();
    let before = names(&dir);
    m.backend.update(|a| assert!(a.remove(&key)));
    thread::sleep(KERNEL_EXPIRY);
    assert_eq!(names(&dir), before);
    m.clock.advance(Duration::from_mins(1));
    thread::sleep(KERNEL_EXPIRY);
    assert_eq!(names(&dir).len() + 1, before.len());
}

#[test]
fn a_quiet_series_keeps_its_listing_past_the_active_ttl() {
    let Some(m) = mounted_with(100, Policy::default()) else {
        return;
    };
    let dir = m.file(&shared_key()).parent().expect("series").to_owned();
    names(&dir);
    m.clock.advance(Duration::from_hours(1));
    thread::sleep(KERNEL_EXPIRY);
    names(&dir);
    let before = m.backend.calls(Op::Instances);
    m.clock.advance(Duration::from_mins(30));
    thread::sleep(KERNEL_EXPIRY);
    names(&dir);
    assert_eq!(m.backend.calls(Op::Instances), before);
}

#[test]
fn a_remount_with_a_disk_cache_reads_without_the_server() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("cache root");
    let disk = || {
        Some(DiskOptions {
            dir: root.path().join("cache"),
            max: 1 << 30,
            blob_ttl: Duration::from_hours(720),
        })
    };
    let Some(mut m) = mounted_on(100, Policy::default(), disk()) else {
        return;
    };
    let a = Archive::standard();
    let mut dirs: Vec<PathBuf> = a.keys().iter().map(|k| m.file(k)).collect();
    for p in &dirs {
        fs::read(p).expect("read");
    }
    dirs = dirs
        .iter()
        .map(|p| p.parent().expect("series").to_owned())
        .collect();
    m.clock.advance(Duration::from_hours(1));
    thread::sleep(KERNEL_EXPIRY);
    for d in &dirs {
        names(d);
    }
    let (fetches, listings) = (m.backend.calls(Op::Fetch), m.backend.calls(Op::Instances));
    assert_eq!(fetches, a.keys().len());

    m.start(100, Policy::default(), disk());
    for k in a.keys() {
        assert_eq!(
            fs::read(m.file(&k)).expect("read"),
            *a.content(&k).expect("content")
        );
    }
    assert_eq!(m.backend.calls(Op::Fetch), fetches);
    assert_eq!(m.backend.calls(Op::Instances), listings);
}

#[test]
fn yaml_files_read_through_the_mount() {
    let Some(mut m) = mounted(100) else {
        return;
    };
    let k = first_key();
    let yaml = m.file(&k).with_extension("yaml");
    assert!(!yaml.exists(), "the YAML view is off by default");

    m.yaml = Some(Yaml {
        bulk: Bulk::Summary,
        inline: 0,
    });
    m.start(100, Policy::default(), None);
    let text = fs::read_to_string(&yaml).expect("read");
    assert!(
        text.starts_with(&format!(
            "# dicomfs yaml v1 (lossy). SOPInstanceUID: {}\n",
            k.instance
        )),
        "{text}"
    );
    assert!(text.contains("PixelData:"), "{text}");
    assert_eq!(fs::metadata(&yaml).expect("stat").len(), text.len() as u64);
    let series = yaml.parent().expect("series").join("series.yaml");
    let study = series
        .parent()
        .and_then(Path::parent)
        .expect("study")
        .join("study.yaml");
    assert!(
        fs::read_to_string(series)
            .expect("read")
            .contains(k.instance.as_str())
    );
    assert!(
        fs::read_to_string(study)
            .expect("read")
            .contains(k.series.as_str())
    );
}

#[test]
fn query_names_list_the_matching_studies() {
    let Some(m) = mounted(100) else { return };
    assert_eq!(names(&m.path("query")), Vec::<String>::new());
    let a = Archive::standard();
    let ct = [1, 3].map(fixture::study_uid);
    let mut found: Vec<Vec<u8>> = files(&m.path("query/Modality=CT"))
        .iter()
        .map(|p| fs::read(p).expect("read"))
        .collect();
    let mut expected: Vec<Vec<u8>> = a
        .keys()
        .iter()
        .filter(|k| ct.contains(&k.study.as_str().to_owned()))
        .map(|k| a.content(k).expect("content").to_vec())
        .collect();
    found.sort();
    expected.sort();
    assert_eq!(found, expected);
    assert_eq!(
        names(&m.path("query/PatientName=DOE^J*,StudyDate=20230610")).len(),
        1
    );
    for bad in ["query/CT", "query/Bogus=1", "query/StudyDate=2024"] {
        assert_eq!(
            errno(fs::metadata(m.path(bad))),
            Some(Errno::ENOENT),
            "{bad}"
        );
    }
    assert_eq!(
        errno(fs::create_dir(m.path("query/new"))),
        Some(Errno::EROFS)
    );
}

/// Mounts with `upload/` shown.
fn uploading() -> Option<Mounted> {
    let mut m = mounted(100)?;
    m.upload = true;
    m.start(100, Policy::default(), None);
    Some(m)
}

fn verifying() -> Option<Mounted> {
    let mut m = mounted(100)?;
    m.upload = true;
    m.verify = true;
    m.start(100, Policy::default(), None);
    Some(m)
}

fn mode(p: &Path) -> u32 {
    fs::metadata(p).expect("stat").permissions().mode() & 0o7777
}

#[test]
fn upload_is_shown_only_with_the_flag() {
    let Some(mut m) = mounted(100) else { return };
    assert!(!names(&m.path("")).contains(&"upload".to_owned()));
    assert_eq!(errno(fs::metadata(m.path("upload"))), Some(Errno::ENOENT));

    m.upload = true;
    m.start(100, Policy::default(), None);
    assert_eq!(
        names(&m.path("")),
        ["dates", "patients", "query", "studies", "upload"]
    );
    assert_eq!(mode(&m.path("upload")), 0o700);
    assert_eq!(mode(&m.path("studies")), 0o500);
    assert_eq!(mode(&m.file(&first_key())), 0o400);
}

#[test]
fn directories_in_upload_change_only_the_namespace() {
    let Some(m) = uploading() else { return };
    let before = calls(&m.backend);
    fs::create_dir_all(m.path("upload/a/b/c")).expect("mkdir -p");
    assert_eq!(names(&m.path("upload/a/b")), ["c"]);
    assert_eq!(mode(&m.path("upload/a/b/c")), 0o700);
    assert_eq!(
        errno(fs::create_dir(m.path("upload/a"))),
        Some(Errno::EEXIST)
    );

    let ino = fs::metadata(m.path("upload/a")).expect("stat").ino();
    fs::rename(m.path("upload/a"), m.path("upload/x")).expect("mv");
    assert_eq!(names(&m.path("upload")), ["x"]);
    assert_eq!(fs::metadata(m.path("upload/x")).expect("stat").ino(), ino);
    assert_eq!(names(&m.path("upload/x/b")), ["c"]);
    fs::rename(m.path("upload/x/b/c"), m.path("upload/c")).expect("mv up");
    assert_eq!(names(&m.path("upload")), ["c", "x"]);

    assert_eq!(
        errno(fs::remove_dir(m.path("upload/x"))),
        Some(Errno::ENOTEMPTY)
    );
    assert_eq!(
        errno(fs::remove_file(m.path("upload/c"))),
        Some(Errno::EISDIR)
    );
    fs::remove_dir_all(m.path("upload/x")).expect("rm -r");
    fs::remove_dir(m.path("upload/c")).expect("rmdir");
    assert_eq!(errno(fs::metadata(m.path("upload/c"))), Some(Errno::ENOENT));
    fs::create_dir(m.path("upload/c")).expect("the name again");
    assert!(fs::metadata(m.path("upload/c")).expect("stat").is_dir());
    fs::remove_dir(m.path("upload/c")).expect("rmdir");
    assert_eq!(names(&m.path("upload")), Vec::<String>::new());
    assert_eq!(calls(&m.backend), before, "a change reached the backend");
}

#[test]
fn rename_flags_in_upload() {
    use nix::fcntl::{RenameFlags, renameat2};
    let Some(m) = uploading() else { return };
    fs::create_dir(m.path("upload/a")).expect("mkdir");
    fs::create_dir(m.path("upload/b")).expect("mkdir");
    let dir = fs::File::open(m.path("upload")).expect("open upload/");
    let mv = |from: &str, to: &str, flags| renameat2(&dir, from, &dir, to, flags);
    assert_eq!(
        mv("a", "b", RenameFlags::RENAME_NOREPLACE),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        mv("a", "b", RenameFlags::RENAME_EXCHANGE),
        Err(Errno::EINVAL)
    );
    assert_eq!(mv("a", "c", RenameFlags::RENAME_NOREPLACE), Ok(()));
    assert_eq!(names(&m.path("upload")), ["b", "c"]);
}

#[test]
fn every_change_outside_upload_is_refused() {
    let Some(m) = uploading() else { return };
    let root = nix::unistd::getuid().is_root();
    let (denied, cross) = if root {
        (Errno::EROFS, Errno::EXDEV)
    } else {
        (Errno::EACCES, Errno::EACCES)
    };
    let existing = m.file(&first_key());
    fs::create_dir(m.path("upload/a")).expect("mkdir");
    assert_eq!(errno(fs::File::create(m.path("new"))), Some(denied));
    assert_eq!(errno(fs::create_dir(m.path("studies/x"))), Some(denied));
    assert_eq!(errno(fs::remove_file(&existing)), Some(denied));
    assert_eq!(errno(fs::remove_dir(m.path("studies"))), Some(denied));
    let rw = fs::OpenOptions::new().append(true).open(&existing);
    assert_eq!(errno(rw), Some(denied));
    let to_studies = fs::rename(m.path("upload/a"), m.path("studies/a"));
    assert_eq!(errno(to_studies), Some(cross));
    let from_studies = fs::rename(m.path("studies"), m.path("upload/s"));
    assert_eq!(errno(from_studies), Some(cross));
    assert_eq!(names(&m.path("upload")), ["a"]);
    assert_eq!(m.backend.calls(Op::Store), 0);
}

/// Takes an instance out of the archive and returns its key and file, so that a store of the
/// file adds an instance.
fn held_out(m: &Mounted, k: &InstanceKey) -> Vec<u8> {
    let mut file = Vec::new();
    m.backend.update(|a| {
        file = a.content(k).expect("in the archive").to_vec();
        assert!(a.remove(k));
    });
    file
}

fn second_key() -> InstanceKey {
    let keys = Archive::standard().keys();
    keys.get(1).expect("two instances").clone()
}

/// A file outside the mount with `content`.
fn source(m: &Mounted, name: &str, content: &[u8]) -> PathBuf {
    let p = m.spool.path().join(name);
    fs::write(&p, content).expect("source file");
    p
}

/// Waits until `done` holds: a release, which ends a failed entry, follows `close` without
/// waiting.
fn eventually(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn run(cmd: &mut Command) -> bool {
    cmd.status().expect("the tool runs").success()
}

/// Writes `content` to a new `p` and returns the error of `close`.
fn written(p: &Path, content: &[u8]) -> Option<Errno> {
    let mut f = fs::File::create(p).expect("create");
    f.write_all(content).expect("write");
    nix::unistd::close(f).err()
}

#[test]
fn copied_files_are_stored_and_read_from_the_server() {
    let Some(m) = uploading() else { return };
    let (a, b) = (first_key(), second_key());
    let (fa, fb) = (held_out(&m, &a), held_out(&m, &b));
    assert_eq!(errno(fs::metadata(m.file(&a))), Some(Errno::ENOENT));

    let src = source(&m, "a.dcm", &fa);
    fs::create_dir(m.path("upload/in")).expect("mkdir");
    assert!(run(Command::new("cp").arg(&src).arg(m.path("upload/in/"))));
    assert_eq!(m.backend.calls(Op::Store), 1);
    assert_eq!(names(&m.path("upload/in")), ["a.dcm"]);
    assert_eq!(mode(&m.path("upload/in/a.dcm")), 0o600);
    let fetches = m.backend.calls(Op::Fetch);
    assert_eq!(fs::read(m.path("upload/in/a.dcm")).expect("read"), fa);
    assert!(m.backend.calls(Op::Fetch) > fetches, "read from the server");
    assert_eq!(fs::read(m.file(&a)).expect("in studies/"), fa);

    let shell = format!(
        "cat '{}' > '{}'",
        source(&m, "b.dcm", &fb).display(),
        m.path("upload/b.dcm").display()
    );
    assert!(run(Command::new("sh").arg("-c").arg(shell)));
    assert_eq!(
        m.backend.calls(Op::Store),
        2,
        "the empty flush stores nothing"
    );
    assert_eq!(fs::read(m.path("upload/b.dcm")).expect("read"), fb);
    assert_eq!(fs::read(m.file(&b)).expect("in studies/"), fb);
}

#[test]
fn copy_tools_store_once_each() {
    let Some(m) = uploading() else { return };
    let (a, b) = (first_key(), second_key());
    let (fa, fb) = (held_out(&m, &a), held_out(&m, &b));
    let src = source(&m, "a.dcm", &fa);

    assert!(run(Command::new("rsync")
        .arg("-t")
        .arg(&src)
        .arg(m.path("upload/"))));
    assert_eq!(
        names(&m.path("upload")),
        ["a.dcm"],
        "the temporary name is gone"
    );
    assert_eq!(m.backend.calls(Op::Store), 1);

    let dd = Command::new("dd")
        .arg(format!("if={}", source(&m, "b.dcm", &fb).display()))
        .arg(format!("of={}", m.path("upload/b.dcm").display()))
        .arg("bs=1000")
        .arg("status=none")
        .status()
        .expect("dd runs");
    assert!(dd.success());
    assert_eq!(m.backend.calls(Op::Store), 2);
    assert_eq!(fs::read(m.path("upload/b.dcm")).expect("read"), fb);

    let p = m.path("upload/b.dcm");
    fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).expect("chmod is accepted");
    fs::File::options()
        .write(true)
        .open(&p)
        .expect("open")
        .set_modified(SystemTime::UNIX_EPOCH)
        .expect("utimens is accepted");
    assert_eq!(m.backend.calls(Op::Store), 2, "attributes store nothing");
    assert_eq!(mode(&p), 0o600);
}

#[test]
fn a_failed_store_leaves_no_entry() {
    let Some(m) = uploading() else { return };
    let text = source(&m, "t.txt", b"not DICOM\n");
    assert!(!run(Command::new("cp").arg(&text).arg(m.path("upload/"))));
    assert_eq!(
        written(&m.path("upload/w.dcm"), b"not DICOM\n"),
        Some(Errno::EINVAL)
    );
    eventually("invalid files leave", || {
        names(&m.path("upload")).is_empty()
    });
    assert_eq!(
        m.backend.calls(Op::Store),
        0,
        "invalid files are never sent"
    );

    let k = first_key();
    let f = held_out(&m, &k);
    m.backend.set_refusal(Some(|| UploadError::Exists));
    assert_eq!(written(&m.path("upload/x.dcm"), &f), Some(Errno::EEXIST));
    eventually("refused files leave", || {
        names(&m.path("upload")).is_empty()
    });
    m.backend
        .set_refusal(Some(|| UploadError::Refused("no".into())));
    assert!(!run(Command::new("cp")
        .arg(source(&m, "x.dcm", &f))
        .arg(m.path("upload/"))));
    eventually("refused copies leave", || {
        names(&m.path("upload")).is_empty()
    });
    assert_eq!(errno(fs::metadata(m.file(&k))), Some(Errno::ENOENT));

    m.backend.set_refusal(None);
    drop(fs::File::create(m.path("upload/empty.dcm")).expect("touch"));
    eventually("empty files leave", || names(&m.path("upload")).is_empty());
    assert_eq!(written(&m.path("upload/x.dcm"), &f), None);
    assert_eq!(names(&m.path("upload")), ["x.dcm"]);
}

#[test]
fn files_over_the_limit_are_refused() {
    let Some(mut m) = uploading() else { return };
    m.max_bytes = 100;
    m.start(100, Policy::default(), None);
    let mut f = fs::File::create(m.path("upload/big.dcm")).expect("create");
    let e = f.write_all(&[0; 101]).expect_err("over the limit");
    assert_eq!(e.raw_os_error(), Some(Errno::EFBIG as i32));
    drop(f);
    eventually("the empty file leaves", || {
        names(&m.path("upload")).is_empty()
    });
    let shrink = fs::File::create(m.path("upload/t.dcm")).expect("create");
    assert_eq!(errno(shrink.set_len(101)), Some(Errno::EFBIG));
}

#[test]
fn a_new_copy_onto_a_stored_path_replaces_it() {
    let Some(m) = uploading() else { return };
    let (a, b) = (first_key(), second_key());
    let (fa, fb) = (held_out(&m, &a), held_out(&m, &b));
    let p = m.path("upload/x.dcm");
    assert_eq!(written(&p, &fa), None);
    let fetches = m.backend.calls(Op::Fetch);
    assert!(run(Command::new("cp").arg(source(&m, "b", &fb)).arg(&p)));
    assert_eq!(
        m.backend.calls(Op::Fetch),
        fetches,
        "cp onto a stored path fetches nothing"
    );
    assert_eq!(fs::read(&p).expect("read"), fb);
    assert_eq!(fs::read(m.file(&a)).expect("the server keeps both"), fa);

    m.backend.set_refusal(Some(|| UploadError::Exists));
    assert_eq!(written(&p, &fa), Some(Errno::EEXIST));
    eventually("the failed path leaves", || {
        names(&m.path("upload")).is_empty()
    });
    assert_eq!(fs::read(m.file(&b)).expect("the server keeps it"), fb);
}

#[test]
fn an_edit_of_a_stored_file_starts_from_the_server_copy() {
    let Some(m) = verifying() else { return };
    let k = first_key();
    let f = held_out(&m, &k);
    let p = m.path("upload/x.dcm");
    assert_eq!(written(&p, &f), None);

    let mut rw = fs::File::options()
        .read(true)
        .write(true)
        .open(&p)
        .expect("open");
    let mut head = [0; 132];
    rw.read_exact(&mut head).expect("read");
    assert_eq!(head[..], f[..132]);
    rw.seek(SeekFrom::Start(0)).expect("seek");
    rw.write_all(&head).expect("write");
    assert_eq!(nix::unistd::close(rw), Ok(()));
    assert_eq!(
        m.backend.calls(Op::Store),
        2,
        "a changed file is stored again"
    );
    assert_eq!(fs::read(&p).expect("read"), f);

    let mut add = fs::File::options().append(true).open(&p).expect("open");
    add.write_all(b"x").expect("append");
    assert_eq!(
        nix::unistd::close(add),
        Err(Errno::EINVAL),
        "trailing bytes"
    );
    eventually("the broken file leaves", || {
        names(&m.path("upload")).is_empty()
    });
}

#[test]
fn an_entry_removed_during_its_store_stays_removed() {
    let Some(m) = uploading() else { return };
    let k = first_key();
    let f = held_out(&m, &k);
    m.backend.set_latency(Op::Store, Duration::from_millis(500));
    let p = m.path("upload/x.dcm");
    let writer = {
        let (p, f) = (p.clone(), f.clone());
        thread::spawn(move || written(&p, &f))
    };
    eventually("the store starts", || m.backend.calls(Op::Store) == 1);
    fs::remove_file(&p).expect("rm during the store");
    assert_eq!(writer.join().expect("writer"), None, "the server stored it");
    assert_eq!(names(&m.path("upload")), Vec::<String>::new());
    assert_eq!(fs::read(m.file(&k)).expect("in studies/"), f);
}

#[test]
fn a_redirect_onto_a_stored_path_stores_at_the_last_close() {
    let Some(m) = uploading() else { return };
    let k = first_key();
    let f = held_out(&m, &k);
    let p = m.path("upload/x.dcm");
    assert_eq!(written(&p, &f), None);

    let mut out = fs::File::create(&p).expect("open with O_TRUNC, as > does");
    let dup = out.try_clone().expect("dup");
    assert_eq!(nix::unistd::close(dup), Err(Errno::EINVAL), "empty so far");
    out.write_all(&f).expect("write");
    assert_eq!(nix::unistd::close(out), Ok(()));
    assert_eq!(m.backend.calls(Op::Store), 2);
    assert_eq!(names(&m.path("upload")), ["x.dcm"]);
    assert_eq!(fs::read(&p).expect("read"), f);
}

#[test]
fn emptying_a_stored_file_fails_and_removes_it() {
    let Some(m) = uploading() else { return };
    let key = first_key();
    let file = held_out(&m, &key);
    let dir = m.path("upload");
    for name in ["trunc.dcm", "tool.dcm", "path.dcm"] {
        assert_eq!(written(&dir.join(name), &file), None);
    }

    let trunc = fs::File::create(dir.join("trunc.dcm")).expect("open with O_TRUNC");
    assert_eq!(nix::unistd::close(trunc), Err(Errno::EINVAL));
    let tool = fs::File::options()
        .write(true)
        .open(dir.join("tool.dcm"))
        .expect("open as truncate(1) does");
    tool.set_len(0).expect("ftruncate");
    assert_eq!(nix::unistd::close(tool), Err(Errno::EINVAL));
    let path = nix::unistd::truncate(&dir.join("path.dcm"), 0);
    assert_eq!(
        path,
        Err(Errno::EINVAL),
        "a change without a handle stores at once"
    );
    eventually("emptied files leave", || names(&dir).is_empty());
    assert_eq!(m.backend.calls(Op::Store), 3, "empty files are never sent");
    assert_eq!(fs::read(m.file(&key)).expect("the server keeps it"), file);
}

#[test]
fn only_verification_refuses_a_cut_file_before_sending_it() {
    for verify in [false, true] {
        let Some(m) = (if verify { verifying() } else { uploading() }) else {
            return;
        };
        let f = held_out(&m, &first_key());
        let (closed, sent) = if verify {
            (Some(Errno::EINVAL), 0)
        } else {
            (Some(Errno::EIO), 1)
        };
        let p = m.path("upload/cut.dcm");
        assert_eq!(written(&p, &f[..f.len() - 1]), closed, "verify: {verify}");
        assert_eq!(m.backend.calls(Op::Store), sent, "verify: {verify}");
        eventually("the failed file leaves", || {
            names(&m.path("upload")).is_empty()
        });
    }
}

#[test]
fn files_without_an_identity_fail_and_are_never_sent() {
    for verify in [false, true] {
        let Some(m) = (if verify { verifying() } else { uploading() }) else {
            return;
        };
        let created = fs::File::create(m.path("upload/new.dcm")).expect("create");
        assert_eq!(nix::unistd::close(created), Err(Errno::EINVAL));
        let empty = source(&m, "e.dcm", b"");
        assert!(!run(Command::new("cp").arg(&empty).arg(m.path("upload/"))));
        Command::new("touch")
            .arg(m.path("upload/t.dcm"))
            .status()
            .expect("touch runs");
        assert_eq!(
            written(&m.path("upload/w.dcm"), b"not DICOM\n"),
            Some(Errno::EINVAL)
        );
        eventually("the failed files leave", || {
            names(&m.path("upload")).is_empty()
        });
        assert_eq!(m.backend.calls(Op::Store), 0, "verify: {verify}");
    }
}

#[test]
fn files_opened_in_order_are_fetched_ahead() {
    let Some(mut m) = mounted(100) else { return };
    m.read_ahead = 2;
    m.start(100, Policy::default(), None);
    let a = Archive::standard();
    let keys = a
        .studies()
        .into_iter()
        .flat_map(|s| a.series(&s.uid))
        .map(|se| a.instances(&se.study, &se.uid))
        .find(|i| i.len() >= 3)
        .expect("the fixture has a series of three instances");
    let k = &keys[0].key;
    let listed: Vec<PathBuf> = fs::read_dir(m.path(&format!("studies/{}/{}", k.study, k.series)))
        .expect("read_dir")
        .map(|e| e.expect("entry").path())
        .collect();
    let fetches = || m.backend.calls(Op::Fetch);
    fs::read(&listed[0]).expect("read");
    assert_eq!(fetches(), 1, "one open fetches nothing ahead");
    fs::read(&listed[1]).expect("read");
    let expected = listed.len().min(4);
    eventually("the next files are fetched ahead", || fetches() == expected);
    for p in &listed[2..expected] {
        let i = keys
            .iter()
            .find(|i| m.file(&i.key) == *p)
            .expect("a listed instance");
        assert_eq!(
            fs::read(p).expect("read"),
            *a.content(&i.key).expect("content")
        );
    }
    assert_eq!(
        fetches(),
        expected,
        "the files fetched ahead were fetched again"
    );
}

#[test]
fn an_instance_above_the_size_limit_fails_with_efbig() {
    let Some(mut m) = mounted(100) else { return };
    let k = first_key();
    let content = Archive::standard().content(&k).expect("content").to_vec();
    let size = content.len() as u64;
    m.max_instance = size - 1;
    m.start(100, Policy::default(), None);
    assert_eq!(errno(fs::read(m.file(&k))), Some(Errno::EFBIG));
    m.max_instance = size;
    m.start(100, Policy::default(), None);
    assert_eq!(fs::read(m.file(&k)).expect("read"), content);
}
