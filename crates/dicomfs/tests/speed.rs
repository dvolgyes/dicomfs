//! Speed of uploads and downloads through a kernel mount over a real Orthanc server, with each
//! backend, and of the same transfers through the backend alone as a baseline.
//!
//! Need Docker, `/dev/fuse` and a release build; run in the `speed` profile. The tests check
//! that every transfer is complete and correct, and print the speeds to stderr; they do not
//! fail on a slow result. `DICOMFS_SPEED_FILES`, `DICOMFS_SPEED_LARGE_MIB` and
//! `DICOMFS_SPEED_TRIALS` change the load.

#![allow(clippy::missing_panics_doc, clippy::print_stderr)]

mod common;

use std::{
    fmt::Write as _,
    fs,
    io::Cursor,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use common::{dicomweb, dimse, settings};
use dicomfs::{Settings, Uploading};
use dicomfs_core::{Backend, InstanceKey, Upload, identify};
use dicomfs_testkit::{
    contract::same_data_set,
    fixture::{self, FRAME_BYTES},
    orthanc::Orthanc,
};
use tokio::runtime::Runtime;

const MIB: f64 = 1024.0 * 1024.0;
const WRITERS: usize = 4;

/// Size of one measurement.
#[derive(Debug, Clone, Copy)]
struct Load {
    files: u32,
    large_frames: u32,
    trials: u32,
}

impl Load {
    fn from_env() -> Self {
        let get = |name: &str, default: u32| {
            std::env::var(name).map_or(default, |v| {
                v.parse()
                    .unwrap_or_else(|_| panic!("{name} must be a positive integer"))
            })
        };
        let per_mib = u32::try_from((1 << 20) / FRAME_BYTES).expect("frames in one MiB");
        let load = Self {
            files: get("DICOMFS_SPEED_FILES", 100),
            large_frames: get("DICOMFS_SPEED_LARGE_MIB", 128) * per_mib,
            trials: get("DICOMFS_SPEED_TRIALS", 3),
        };
        assert!(
            load.files > 0 && load.large_frames > 0 && load.trials > 0,
            "the load must not be empty"
        );
        load
    }
}

/// Instances of one transfer, with their source files.
#[derive(Debug)]
struct Set {
    study: String,
    series: String,
    files: Vec<(InstanceKey, PathBuf, Vec<u8>)>,
}

impl Set {
    fn new(dir: &Path, prefix: String, count: u32, frames: u32) -> Self {
        let src = dir.join(prefix.replace('.', "_"));
        fs::create_dir(&src).expect("source directory");
        let files = (1..=count)
            .map(|n| {
                let f = fixture::noise(&prefix, n, frames);
                let key = identify(Cursor::new(&f), u64::MAX)
                    .expect("a valid fixture")
                    .key;
                let p = src.join(format!("{n}.dcm"));
                fs::write(&p, &f).expect("source file");
                (key, p, f)
            })
            .collect();
        Self {
            series: format!("{prefix}.1"),
            study: prefix,
            files,
        }
    }

    fn bytes(&self) -> u64 {
        self.files.iter().map(|(_, _, f)| f.len() as u64).sum()
    }

    fn count(&self) -> u32 {
        u32::try_from(self.files.len()).expect("file count")
    }

    fn sources(&self) -> Vec<&Path> {
        self.files.iter().map(|(_, p, _)| p.as_path()).collect()
    }

    fn series_dir(&self, mount: &Path) -> PathBuf {
        mount.join(format!("studies/{}/{}", self.study, self.series))
    }

    /// Asserts that `dir` holds exactly the instances of the set.
    fn check(&self, dir: &Path, same: fn(&[u8], &[u8]) -> bool) {
        let mut found: Vec<String> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        found.sort();
        let mut wanted: Vec<String> = self
            .files
            .iter()
            .map(|(k, _, _)| format!("{}.dcm", k.instance))
            .collect();
        wanted.sort();
        assert_eq!(found, wanted, "the series holds every instance");
        for (k, _, f) in &self.files {
            let read = fs::read(dir.join(format!("{}.dcm", k.instance))).expect("read");
            assert!(same(&read, f), "{} differs", k.instance);
        }
    }
}

/// Times of one kind of transfer over all trials.
#[derive(Debug)]
struct Row {
    what: String,
    files: u32,
    bytes: u64,
    secs: Vec<f64>,
}

#[derive(Debug, Default)]
struct Report(Vec<Row>);

impl Report {
    fn add(&mut self, what: impl Into<String>, set: &Set, took: Duration) {
        let what = what.into();
        let secs = took.as_secs_f64();
        match self.0.iter_mut().find(|r| r.what == what) {
            Some(r) => r.secs.push(secs),
            None => self.0.push(Row {
                what,
                files: set.count(),
                bytes: set.bytes(),
                secs: vec![secs],
            }),
        }
    }

    fn render(&self, title: &str) -> String {
        let mut out = format!(
            "\n{title}\nmedian [slowest, fastest] of each trial\n\n| Transfer | Files | MiB | MiB/s | files/s |\n| -- | --: | --: | -- | -- |\n"
        );
        for r in &self.0 {
            let mut secs = r.secs.clone();
            secs.sort_by(f64::total_cmp);
            let (lo, mid, hi) = (secs[secs.len() - 1], secs[secs.len() / 2], secs[0]);
            #[allow(clippy::cast_precision_loss)]
            let (mib, files) = (r.bytes as f64 / MIB, f64::from(r.files));
            let rate = |n: f64| format!("{:.1} [{:.1}, {:.1}]", n / mid, n / lo, n / hi);
            let _ = writeln!(
                out,
                "| {} | {} | {mib:.0} | {} | {} |",
                r.what,
                r.files,
                rate(mib),
                rate(files)
            );
        }
        out
    }
}

fn cp(from: &[&Path], to: &Path) -> Command {
    let mut c = Command::new("cp");
    c.arg("-r").args(from).arg(to);
    c
}

fn timed(c: &mut Command) -> Duration {
    let start = Instant::now();
    let ok = c.status().expect("cp runs").success();
    let took = start.elapsed();
    assert!(ok, "{c:?} failed");
    took
}

/// Copies the sources of `set` with `writers` parallel `cp` processes into `to`.
fn copied(set: &Set, writers: usize, to: &Path) -> Duration {
    fs::create_dir(to).expect("target directory");
    let sources = set.sources();
    let chunk = sources.len().div_ceil(writers);
    let start = Instant::now();
    let children: Vec<_> = sources
        .chunks(chunk)
        .map(|c| cp(c, to).spawn().expect("cp runs"))
        .collect();
    for mut c in children {
        assert!(c.wait().expect("cp ends").success(), "cp failed");
    }
    start.elapsed()
}

/// One backend over Orthanc, with its measurements.
struct Bench<B> {
    load: Load,
    rt: Runtime,
    b: Arc<B>,
    spool: tempfile::TempDir,
    /// Compares a downloaded file with its source.
    same: fn(&[u8], &[u8]) -> bool,
    report: Report,
}

impl<B: Backend + Upload + 'static> Bench<B> {
    fn mount(&self, at: &Path) -> dicomfs::Mount {
        let upload = Uploading {
            to: self.b.clone(),
            spool: self.spool.path().join("spool"),
            max_bytes: 1 << 30,
            concurrency: WRITERS,
            verify: false,
        };
        let base = settings(Some(upload));
        let s = Settings {
            tree: dicomfs_vfs::Options {
                limit: usize::try_from(self.load.files).expect("file count") + 10,
                ..base.tree
            },
            ..base
        };
        dicomfs::mount(self.b.clone(), at, s, self.rt.handle().clone()).expect("mount")
    }

    fn trial(&mut self, work: &Path, t: u32) {
        let set = |n: u32, count: u32, frames: u32| {
            Set::new(work, format!("2.25.3000.{t}.{n}"), count, frames)
        };
        let (files, frames) = (self.load.files, self.load.large_frames);
        let serial = set(1, files, 1);
        let parallel = set(2, files, 1);
        let large = set(3, 1, frames);
        let direct = set(4, files, 1);
        let direct_large = set(5, 1, frames);

        let at = work.join("mnt");
        fs::create_dir(&at).expect("mount point");
        let m = self.mount(&at);
        let up = at.join("upload");
        let r = &mut self.report;
        r.add(
            "upload, mount, cp",
            &serial,
            copied(&serial, 1, &up.join("serial")),
        );
        r.add(
            "upload, mount, 4 × cp",
            &parallel,
            copied(&parallel, WRITERS, &up.join("parallel")),
        );
        r.add(
            "upload, mount, cp, large",
            &large,
            copied(&large, 1, &up.join("large")),
        );
        self.store(&direct, "upload, backend");
        self.store(&direct_large, "upload, backend, large");
        m.unmount().expect("unmount");

        let m = self.mount(&at);
        for (s, what) in [(&serial, ""), (&large, ", large")] {
            for again in ["", " again"] {
                let to = work.join(format!("{}{again}", s.study));
                let took = timed(&mut cp(&[&s.series_dir(&at)], &to));
                self.report
                    .add(format!("download, mount, cp{again}{what}"), s, took);
                s.check(&to, self.same);
                fs::set_permissions(&to, fs::Permissions::from_mode(0o700)).expect("chmod");
            }
        }
        m.unmount().expect("unmount");
        self.fetch(&direct, "download, backend");
        self.fetch(&direct_large, "download, backend, large");
    }

    fn store(&mut self, s: &Set, what: &str) {
        let start = Instant::now();
        for (_, _, f) in &s.files {
            let item = identify(Cursor::new(f), u64::MAX).expect("a valid fixture");
            let mut src: &[u8] = f;
            self.rt
                .block_on(self.b.store(&mut src, &item))
                .expect("store");
        }
        self.report.add(what, s, start.elapsed());
    }

    fn fetch(&mut self, s: &Set, what: &str) {
        let mut read = Vec::new();
        let start = Instant::now();
        for (k, _, _) in &s.files {
            let mut out = Vec::new();
            self.rt.block_on(self.b.fetch(k, &mut out)).expect("fetch");
            read.push(out);
        }
        self.report.add(what, s, start.elapsed());
        for ((k, _, f), r) in s.files.iter().zip(&read) {
            assert!((self.same)(r, f), "{} differs", k.instance);
        }
    }
}

/// Measures `backend` over Orthanc and prints the report. `same` compares a downloaded file
/// with its source.
fn measure<B: Backend + Upload + 'static>(
    name: &str,
    backend: fn(&Orthanc) -> Arc<B>,
    same: fn(&[u8], &[u8]) -> bool,
) {
    #[allow(clippy::manual_assert)]
    if cfg!(debug_assertions) {
        panic!("speed tests measure optimized code: run them with --release");
    }
    let load = Load::from_env();
    let rt = Runtime::new().expect("runtime");
    let server = rt.block_on(Orthanc::start(&[]));
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("work directory");
    let spool = std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(
            || tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")),
            tempfile::tempdir_in,
        )
        .expect("spool directory");
    let mut bench = Bench {
        load,
        b: backend(&server),
        rt,
        spool,
        same,
        report: Report::default(),
    };
    for t in 1..=load.trials {
        let work = dir.path().join(format!("trial{t}"));
        fs::create_dir(&work).expect("trial directory");
        bench.trial(&work, t);
        fs::remove_dir_all(&work).expect("trial cleanup");
    }
    let mut rows = bench.report.0;
    rows.sort_by(|a, b| a.what.cmp(&b.what));
    eprintln!(
        "{}",
        Report(rows).render(&format!(
            "{name}: {} files of {} KiB and 1 file of {} MiB, {} trials",
            load.files,
            FRAME_BYTES >> 10,
            (u64::from(load.large_frames) * FRAME_BYTES as u64) >> 20,
            load.trials
        ))
    );
}

#[test]
fn speed_dicomweb() {
    measure("DICOMweb", dicomweb, |a, b| a == b);
}

#[test]
fn speed_dimse() {
    measure("DIMSE", dimse, same_data_set);
}
