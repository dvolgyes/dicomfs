//! End-to-end tests through a kernel mount over a real Orthanc server and the DICOMweb
//! backend. Need Docker and `/dev/fuse`; run in the `it` profile.

#![allow(clippy::missing_panics_doc)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, SystemTime},
};

use dicomfs::{Policy, Settings};
use dicomfs_core::SystemClock;
use dicomfs_dicomweb::{Config, DicomWeb};
use dicomfs_testkit::{Archive, fixture, orthanc::Orthanc};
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

#[test]
fn it_the_mount_serves_the_orthanc_archive() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let server = rt.block_on(Orthanc::start(&fixture::standard()));
    let backend = DicomWeb::new(Config {
        url: server.dicomweb().parse().expect("URL"),
        token: None,
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
        allow_insecure_http: false,
        ca: None,
    })
    .expect("loopback http is allowed");
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("mount point");
    let settings = Settings {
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
    };
    let mount = dicomfs::mount(Arc::new(backend), dir.path(), settings, rt.handle().clone())
        .expect("mount");

    let a = Archive::standard();
    for k in a.keys() {
        let p = dir.path().join(format!(
            "studies/{}/{}/{}.dcm",
            k.study, k.series, k.instance
        ));
        let data = fs::read(&p).expect("read");
        assert_eq!(data, *a.content(&k).expect("content"), "{k:?}");
    }
    let mut paths = files(&dir.path().join("patients"));
    paths.sort();
    assert_eq!(paths.len(), a.keys().len());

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
        .args(&paths)
        .output()
        .expect("uv runs");
    assert!(
        out.status.success(),
        "pydicom cannot read a mounted file: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    mount.unmount().expect("unmount");
}
