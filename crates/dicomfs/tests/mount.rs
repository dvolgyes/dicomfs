//! End-to-end tests through a real kernel mount over the fake backend.
//!
//! Each test mounts its own filesystem. Without `/dev/fuse` the tests pass after printing
//! `SKIPPED` to stderr.

#![allow(clippy::missing_panics_doc)]

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime},
};

use dicomfs::{DiskOptions, Mount, Policy, Settings};
use dicomfs_core::{BackendError, InstanceKey};
use dicomfs_testkit::{Archive, FakeBackend, FakeClock, Op, fixture};
use dicomfs_vfs::{
    Options, TRUNCATED,
    yaml::{Bulk, Yaml},
};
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
                upload: self.upload,
            },
            kernel_ttl: Duration::from_secs(1),
            max_idle: 1000,
            cache,
            disk,
            clock: self.clock.clone(),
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
