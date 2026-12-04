//! End-to-end tests through a kernel mount over a real Orthanc server, with each backend, also
//! through an nginx proxy that checks a bearer token, and over a pynetdicom server that checks
//! the DIMSE user identity. Need Docker and `/dev/fuse`; run in the `it` profile.

#![allow(clippy::missing_panics_doc)]

mod common;

use std::{
    fs,
    io::{self, Cursor},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use common::{dicomweb, dimse, settings};
use dicom_dictionary_std::uids;
use dicomfs::Uploading;
use dicomfs::domain::{Backend, Upload, validate};
use dicomfs::testkit::{Archive, contract::same_data_set, fixture};
use dicomfs_harness::{
    orthanc::{AE_TITLE, Options, Orthanc, Pki},
    proxy::Proxy,
    pynetdicom::{self, Expect, Pynetdicom},
};
use nix::{sys::signal::Signal, unistd::Pid};
use tempfile::TempDir;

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

/// Uploads one instance in each transfer syntax through a mount of `store` and reads each back
/// through the mount and through `other`. The file meta group can change only over DIMSE.
fn keeps_syntaxes<B: Backend + Upload + 'static>(
    store: fn(&Orthanc) -> Arc<B>,
    other: fn(&Orthanc) -> Arc<dyn Backend>,
    same: fn(&[u8], &[u8]) -> bool,
) {
    #[expect(deprecated, reason = "servers still store retired syntaxes")]
    let syntaxes = [
        uids::EXPLICIT_VR_LITTLE_ENDIAN,
        uids::IMPLICIT_VR_LITTLE_ENDIAN,
        uids::EXPLICIT_VR_BIG_ENDIAN,
    ];
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let server = rt.block_on(Orthanc::start(&[]));
    let b = store(&server);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("mount point");
    let spool = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("spool");
    let upload = Uploading {
        to: b.clone(),
        spool: spool.path().join("spool"),
        max_bytes: 1 << 30,
        concurrency: 2,
        verify: true,
    };
    let mount = dicomfs::mount(
        b.clone(),
        dir.path(),
        settings(Some(upload)),
        rt.handle().clone(),
    )
    .expect("mount");
    let base = fixture::standard().remove(0);
    for (i, ts) in syntaxes.iter().enumerate() {
        let file = fixture::recoded(&base, &format!("2.25.4000.{i}"), ts);
        let key = validate(Cursor::new(&file), u64::MAX)
            .expect("a valid file")
            .key;
        let from = spool.path().join(format!("{i}.dcm"));
        fs::write(&from, &file).expect("source file");
        assert!(cp(&from, &dir.path().join("upload/")), "{ts}: stored");
        let up = fs::read(dir.path().join(format!("upload/{i}.dcm"))).expect("read upload/");
        assert!(same(&up, &file), "{ts}: through upload/");
        let path = format!("studies/{}/{}/{}.dcm", key.study, key.series, key.instance);
        let down = fs::read(dir.path().join(path)).expect("read studies/");
        assert!(same(&down, &file), "{ts}: through studies/");
        let mut fetched = Vec::new();
        rt.block_on(other(&server).fetch(&key, &mut fetched))
            .expect("the other backend reads the instance");
        assert!(
            same_data_set(&fetched, &file),
            "{ts}: through the other backend"
        );
    }
    mount.unmount().expect("unmount");
}

#[test]
fn it_uploads_keep_the_transfer_syntax_over_dicomweb() {
    keeps_syntaxes(dicomweb, |s| dimse(s), |a, b| a == b);
}

#[test]
fn it_uploads_keep_the_transfer_syntax_over_dimse() {
    keeps_syntaxes(dimse, |s| dicomweb(s), same_data_set);
}

/// A `dicomfs mount` process. Dropping it sends SIGTERM, which unmounts.
struct Process {
    child: Child,
    dir: TempDir,
    log: PathBuf,
}

impl Process {
    /// Starts `dicomfs mount` with `args` and `env`, and waits until the mount shows its root.
    fn mount(args: &[&str], env: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("mount point");
        let log = dir.path().with_extension("log");
        let child = Command::new(env!("CARGO_BIN_EXE_dicomfs"))
            .arg("mount")
            .arg(dir.path())
            .args(args)
            .env_remove("DICOMFS_TOKEN")
            .env_remove("DICOMFS_PASSWORD")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stderr(fs::File::create(&log).expect("log file"))
            .spawn()
            .expect("dicomfs starts");
        let mut p = Self { child, dir, log };
        let end = Instant::now() + Duration::from_secs(30);
        while !p.dir.path().join("studies").exists() {
            let ended = p.child.try_wait().expect("wait");
            assert!(ended.is_none(), "dicomfs ended: {ended:?}\n{}", p.log());
            assert!(Instant::now() < end, "no mount within 30 s\n{}", p.log());
            std::thread::sleep(Duration::from_millis(50));
        }
        p
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn at(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let pid = Pid::from_raw(i32::try_from(self.child.id()).expect("process id"));
        let _ = nix::sys::signal::kill(pid, Signal::SIGTERM);
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.log);
    }
}

/// Writes `content` to a new file of `dir` with `mode`.
fn file(dir: &Path, name: &str, content: &str, mode: u32) -> String {
    let p = dir.join(name);
    fs::write(&p, content).expect("file");
    fs::set_permissions(&p, fs::Permissions::from_mode(mode)).expect("mode");
    p.to_str().expect("UTF-8 path").to_owned()
}

/// Asserts that the mount shows every instance of the standard fixture.
fn shows_the_archive(p: &Process) {
    let a = Archive::standard();
    for k in a.keys() {
        let path = p.at(&format!(
            "studies/{}/{}/{}.dcm",
            k.study, k.series, k.instance
        ));
        let data = fs::read(&path).unwrap_or_else(|e| panic!("{k:?}: {e}\n{}", p.log()));
        assert!(
            same_data_set(&data, &a.content(&k).expect("content")),
            "{k:?}"
        );
    }
}

/// The command reads the credentials from its flags, files and environment, and the server
/// accepts them: HTTP Basic for DICOMweb; DICOM TLS with a client certificate, and a user
/// identity, for DIMSE.
#[test]
fn it_the_command_mounts_a_server_that_needs_credentials() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let pki = Pki::generate();
    let options = Options {
        user: Some(("alice", "s3cret")),
        tls: Some(&pki),
    };
    let server = rt.block_on(Orthanc::start_with(&fixture::standard(), options));
    let secrets = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("secrets");
    let s = secrets.path();
    let password = file(s, "password", "s3cret\n", 0o600);
    let wrong = file(s, "wrong", "secret\n", 0o600);
    let ca = file(s, "ca.pem", &pki.ca, 0o644);
    let cert = file(s, "client.pem", &pki.client_cert, 0o644);
    let key = file(s, "client.key", &pki.client_key, 0o600);
    let url = server.dicomweb();
    let web = ["--dicomweb-url", &url, "--username", "alice"];

    let p = Process::mount(&web, &[("DICOMFS_PASSWORD", "s3cret")]);
    shows_the_archive(&p);
    drop(p);

    let p = Process::mount(&[&web[..], &["--password-file", &wrong]].concat(), &[]);
    let e = fs::read_dir(p.at("studies")).map(|_| ());
    assert_eq!(
        e.as_ref().map_err(io::Error::kind),
        Err(io::ErrorKind::PermissionDenied),
        "{e:?}\n{}",
        p.log()
    );
    drop(p);

    let (host, port) = server.dimse();
    let port = port.to_string();
    let dimse = [
        "--dimse-host",
        &host,
        "--dimse-port",
        &port,
        "--called-ae",
        AE_TITLE,
        "--dimse-tls",
        "--ca-file",
        &ca,
        "--client-cert",
        &cert,
        "--client-key",
        &key,
        "--username",
        "alice",
        "--password-file",
        &password,
    ];
    let p = Process::mount(&dimse, &[]);
    shows_the_archive(&p);
}

/// The number of studies that the mount lists, or the error of the listing.
fn studies(p: &Process) -> io::Result<usize> {
    Ok(fs::read_dir(p.at("studies"))?.count())
}

/// The command sends the identity of its flags, files and environment, and a server that
/// checks it accepts it.
#[test]
fn it_the_command_sends_its_dimse_identity() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let pki = Pki::generate();
    let secrets = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("secrets");
    let s = secrets.path();
    let password = file(s, "password", "s3cret\n", 0o600);
    let wrong = file(s, "wrong", "secret\n", 0o600);
    let token = file(s, "token", "t0ken\n", 0o600);
    let ca = file(s, "ca.pem", &pki.ca, 0o644);
    let cert = file(s, "client.pem", &pki.client_cert, 0o644);
    let key = file(s, "client.key", &pki.client_key, 0o600);
    let count = Archive::standard().studies().len();
    let start = |expect, tls| rt.block_on(Pynetdicom::start(&fixture::standard(), expect, tls));
    let address = |server: &Pynetdicom| {
        let (host, port) = server.dimse();
        [
            "--dimse-host".to_owned(),
            host,
            "--dimse-port".to_owned(),
            port.to_string(),
            "--called-ae".to_owned(),
            pynetdicom::AE_TITLE.to_owned(),
        ]
    };

    let server = start(Expect::Password("alice", "s3cret"), Some(&pki));
    let peer = address(&server);
    let tls = [
        "--dimse-tls",
        "--ca-file",
        &ca,
        "--client-cert",
        &cert,
        "--client-key",
        &key,
    ];
    let base: Vec<&str> = peer
        .iter()
        .map(String::as_str)
        .chain(tls)
        .chain(["--username", "alice"])
        .collect();
    let p = Process::mount(&[&base[..], &["--password-file", &password]].concat(), &[]);
    shows_the_archive(&p);
    drop(p);
    let p = Process::mount(&base, &[("DICOMFS_PASSWORD", "s3cret")]);
    assert_eq!(studies(&p).expect("studies"), count, "{}", p.log());
    drop(p);
    let p = Process::mount(&[&base[..], &["--password-file", &wrong]].concat(), &[]);
    let r = studies(&p);
    assert!(r.is_err(), "{r:?}\n{}", p.log());
    drop(p);
    drop(server);

    let server = start(Expect::User("alice"), None);
    let peer = address(&server);
    let base: Vec<&str> = peer.iter().map(String::as_str).collect();
    let p = Process::mount(&[&base[..], &["--username", "alice"]].concat(), &[]);
    assert_eq!(studies(&p).expect("studies"), count, "{}", p.log());
    drop(p);
    drop(server);

    let server = start(Expect::Jwt("t0ken"), None);
    let peer = address(&server);
    let base: Vec<&str> = peer.iter().map(String::as_str).collect();
    let p = Process::mount(&[&base[..], &["--token-file", &token]].concat(), &[]);
    assert_eq!(studies(&p).expect("studies"), count, "{}", p.log());
    drop(p);
    let p = Process::mount(&base, &[("DICOMFS_TOKEN", "t0ken")]);
    assert_eq!(studies(&p).expect("studies"), count, "{}", p.log());
    drop(p);
    let log = server.log();
    assert_eq!(
        log.matches("identity type=5 user=- bytes=5 verified=True")
            .count(),
        2,
        "{log}"
    );
}

/// The command gives the bearer token of its file or command, and the client certificate,
/// to nginx in front of Orthanc. The token command runs again when nginx takes a new token.
#[test]
fn it_the_command_mounts_through_a_proxy_with_a_token() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let server = rt.block_on(Orthanc::start(&fixture::standard()));
    let pki = Pki::generate();
    let proxy = Proxy::start(&server, &pki, &["first"], true);
    let secrets = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("secrets");
    let s = secrets.path();
    let token = file(s, "token", "first\n", 0o600);
    let wrong = file(s, "wrong", "second\n", 0o600);
    let ca = file(s, "ca.pem", &pki.ca, 0o644);
    let cert = file(s, "client.pem", &pki.client_cert, 0o644);
    let key = file(s, "client.key", &pki.client_key, 0o600);
    let script = file(s, "token.sh", &format!("cat '{token}'"), 0o700);
    let command = format!("sh {script}");
    let url = proxy.dicomweb();
    let web = [
        "--dicomweb-url",
        &url,
        "--ca-file",
        &ca,
        "--client-cert",
        &cert,
        "--client-key",
        &key,
    ];

    let p = Process::mount(&[&web[..], &["--token-file", &token]].concat(), &[]);
    shows_the_archive(&p);
    drop(p);

    let p = Process::mount(&web, &[("DICOMFS_TOKEN", "first")]);
    assert_eq!(
        studies(&p).expect("studies"),
        Archive::standard().studies().len()
    );
    drop(p);

    let p = Process::mount(&[&web[..], &["--token-file", &wrong]].concat(), &[]);
    let e = studies(&p);
    assert_eq!(
        e.as_ref().map_err(io::Error::kind),
        Err(io::ErrorKind::PermissionDenied),
        "{e:?}\n{}",
        p.log()
    );
    drop(p);

    let p = Process::mount(&[&web[..], &["--token-command", &command]].concat(), &[]);
    fs::write(&token, "second\n").expect("token");
    proxy.allow(&["second"]);
    shows_the_archive(&p);
}
