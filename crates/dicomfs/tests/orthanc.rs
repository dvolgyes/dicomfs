//! End-to-end tests through a kernel mount over a real Orthanc server, with each backend.
//! Need Docker and `/dev/fuse`; run in the `it` profile.

#![allow(clippy::missing_panics_doc)]

use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use dicomfs::{Policy, Settings, Uploading};
use dicomfs_core::{Backend, SystemClock, Upload, validate};
use dicomfs_dicomweb::DicomWeb;
use dicomfs_dimse::Dimse;
use dicomfs_testkit::{
    Archive,
    contract::same_data_set,
    fixture,
    orthanc::{self, Orthanc},
};
use dicomfs_vfs::Options;
use jiff::tz::TimeZone;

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

fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir)
        .expect("read_dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn settings(upload: Option<Uploading>) -> Settings {
    Settings {
        tree: Options {
            limit: 100,
            years: 2023..=2024,
            tz: TimeZone::UTC,
            mounted: SystemTime::now(),
            yaml: None,
        },
        kernel_ttl: Duration::from_secs(1),
        max_idle: 1000,
        cache: Policy::default(),
        disk: None,
        clock: Arc::new(SystemClock),
        upload,
    }
}

fn dicomweb(server: &Orthanc) -> Arc<DicomWeb> {
    let backend = DicomWeb::new(dicomfs_dicomweb::Config {
        url: server.dicomweb().parse().expect("URL"),
        token: None,
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
        allow_insecure_http: false,
        ca: None,
    })
    .expect("loopback http is allowed");
    Arc::new(backend)
}

fn dimse(server: &Orthanc) -> Arc<Dimse> {
    let (host, port) = server.dimse();
    let backend = Dimse::new(dicomfs_dimse::Config {
        host,
        port,
        called: orthanc::AE_TITLE.into(),
        calling: "DICOMFS".into(),
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
    })
    .expect("valid configuration");
    Arc::new(backend)
}

/// Asserts that pydicom reads every file of `paths`.
fn pydicom(paths: &[PathBuf]) {
    let out = Command::new("uv")
        .args([
            "run",
            "--quiet",
            "--no-project",
            "--with",
            "pydicom",
            "python",
            "-I",
            "-c",
        ])
        .arg("import sys, pydicom\nfor p in sys.argv[1:]: pydicom.dcmread(p)")
        .args(paths)
        .output()
        .expect("uv runs");
    assert!(
        out.status.success(),
        "pydicom cannot read a mounted file: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Mounts `backend` and reads every instance of the standard fixture through the mount.
/// `same` compares a read file with the stored one.
fn serves(rt: &tokio::runtime::Runtime, backend: Arc<dyn Backend>, same: fn(&[u8], &[u8]) -> bool) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("mount point");
    let mount =
        dicomfs::mount(backend, dir.path(), settings(None), rt.handle().clone()).expect("mount");

    let a = Archive::standard();
    for k in a.keys() {
        let p = dir.path().join(format!(
            "studies/{}/{}/{}.dcm",
            k.study, k.series, k.instance
        ));
        let data = fs::read(&p).expect("read");
        assert!(same(&data, &a.content(&k).expect("content")), "{k:?}");
    }
    let mut paths = files(&dir.path().join("patients"));
    paths.sort();
    assert_eq!(paths.len(), a.keys().len());
    pydicom(&paths);
    mount.unmount().expect("unmount");
}

#[test]
fn it_the_mount_serves_the_orthanc_archive() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let server = rt.block_on(Orthanc::start(&fixture::standard()));
    serves(&rt, dicomweb(&server), |a, b| a == b);
}

#[test]
fn it_the_mount_serves_the_orthanc_archive_over_dimse() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let server = rt.block_on(Orthanc::start(&fixture::standard()));
    serves(&rt, dimse(&server), same_data_set);
}

fn cp(from: &Path, to: &Path) -> bool {
    Command::new("cp")
        .arg(from)
        .arg(to)
        .status()
        .expect("cp runs")
        .success()
}

/// Waits until `p` is gone: a failed entry ends at the release that follows `close`.
fn gone(p: &Path) {
    let end = Instant::now() + Duration::from_secs(5);
    while p.exists() {
        assert!(Instant::now() < end, "{} stays", p.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Copies an instance that the server does not hold into `upload/` of a mount of `store`, and
/// checks it through the mount and through `other`. `same` compares a file read through the
/// mount with the uploaded one.
fn uploads<B: Backend + Upload + 'static>(
    store: fn(&Orthanc) -> Arc<B>,
    other: fn(&Orthanc) -> Arc<dyn Backend>,
    same: fn(&[u8], &[u8]) -> bool,
) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let mut held = fixture::standard();
    let file = held.remove(0);
    let server = rt.block_on(Orthanc::start(&held));
    let key = validate(Cursor::new(&file), u64::MAX)
        .expect("a valid fixture")
        .key;
    let b = store(&server);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("mount point");
    let spool = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("spool");
    let mounted = |b: &Arc<B>| {
        let upload = Uploading {
            to: b.clone(),
            spool: spool.path().join("spool"),
            max_bytes: 1 << 30,
            concurrency: 2,
            verify: true,
        };
        dicomfs::mount(
            b.clone(),
            dir.path(),
            settings(Some(upload)),
            rt.handle().clone(),
        )
        .expect("mount")
    };
    let at = |p: &str| dir.path().join(p);
    let source = |name: &str, content: &[u8]| {
        let p = spool.path().join(name);
        fs::write(&p, content).expect("source file");
        p
    };
    let study = format!("studies/{}/{}/{}.dcm", key.study, key.series, key.instance);

    let mount = mounted(&b);
    assert!(!at(&study).exists());
    fs::create_dir(at("upload/in")).expect("mkdir");
    assert!(cp(&source("a.dcm", &file), &at("upload/in/")));
    assert_eq!(names(&at("upload/in")), ["a.dcm"]);
    assert!(same(&fs::read(at("upload/in/a.dcm")).expect("read"), &file));
    assert!(same(&fs::read(at(&study)).expect("in studies/"), &file));
    let mut fetched = Vec::new();
    rt.block_on(other(&server).fetch(&key, &mut fetched))
        .expect("the other backend reads the instance");
    assert!(same_data_set(&fetched, &file));
    pydicom(&[at("upload/in/a.dcm")]);

    let mut changed = file.clone();
    *changed.last_mut().expect("pixel data") ^= 0xFF;
    assert!(
        cp(&source("changed.dcm", &changed), &at("upload/again.dcm")),
        "Orthanc accepts a second copy of a stored instance"
    );
    let again = fs::read(at("upload/again.dcm")).expect("read");
    assert!(
        same(&again, &file),
        "Orthanc keeps the copy that it stored first"
    );

    let cut = &file[..file.len() - 10];
    assert!(!cp(&source("cut.dcm", cut), &at("upload/cut.dcm")));
    gone(&at("upload/cut.dcm"));
    mount.unmount().expect("unmount");

    let mount = mounted(&b);
    assert_eq!(names(&at("upload")), Vec::<String>::new());
    assert!(same(&fs::read(at(&study)).expect("still stored"), &file));
    mount.unmount().expect("unmount");
}

#[test]
fn it_uploads_reach_orthanc_over_dicomweb() {
    uploads(dicomweb, |s| dimse(s), |a, b| a == b);
}

#[test]
fn it_uploads_reach_orthanc_over_dimse() {
    uploads(dimse, |s| dicomweb(s), same_data_set);
}
