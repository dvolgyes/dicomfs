//! Speed of uploads and downloads through a kernel mount over a real Orthanc server, with each
//! backend, and of the same transfers through the backend alone as a baseline.
//!
//! Need Docker, `/dev/fuse` and a release build; run in the `speed` profile. The tests check
//! that every transfer is complete and correct, and print the speeds to stderr; they do not
//! fail on a slow result. The file sizes spread evenly on a log scale from 100 KiB to 2 MiB.
//! `DICOMFS_SPEED_FILES` and `DICOMFS_SPEED_TRIALS` change the load, and
//! `DICOMFS_SPEED_READ_AHEAD` the read-ahead window (default 4, as the CLI). The second `cp -r`
//! reads from the memory cache only while one set of files fits in it. Parallel transfers get
//! the files in turn, so each gets the same mix of sizes. Orthanc keeps all files of all trials
//! in RAM, so that its disk writes do not disturb the measurement.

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
use dicomfs::domain::{Backend, InstanceKey, Upload, identify};
use dicomfs::testkit::{contract::same_data_set, fixture};
use dicomfs::{Settings, Uploading};
use dicomfs_harness::orthanc::Orthanc;
use tokio::{runtime::Runtime, task::JoinSet};

const MIB: f64 = 1024.0 * 1024.0;
const WRITERS: usize = 4;
/// Sets of files that one trial stores.
const SETS: u64 = 4;
const SMALLEST: f64 = 100.0 * 1024.0;
const LARGEST: f64 = 2.0 * MIB;

/// Size of one measurement.
#[derive(Debug, Clone, Copy)]
struct Load {
    files: u32,
    trials: u32,
    read_ahead: u32,
}

impl Load {
    fn from_env() -> Self {
        let get = |name: &str, default: u32| {
            std::env::var(name).map_or(default, |v| {
                v.parse()
                    .unwrap_or_else(|_| panic!("{name} must be a whole number"))
            })
        };
        let load = Self {
            files: get("DICOMFS_SPEED_FILES", 500),
            trials: get("DICOMFS_SPEED_TRIALS", 5),
            read_ahead: get("DICOMFS_SPEED_READ_AHEAD", 4),
        };
        assert!(
            load.files > 0 && load.trials > 0,
            "the load must not be empty"
        );
        load
    }
}

/// Pixel data size of file `i` of `count`, on a log scale from [`SMALLEST`] to [`LARGEST`].
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the result is a positive size of at most 2 MiB"
)]
fn size(i: u32, count: u32) -> usize {
    let at = if count < 2 {
        0.0
    } else {
        f64::from(i) / f64::from(count - 1)
    };
    (SMALLEST * (LARGEST / SMALLEST).powf(at)) as usize
}

/// Bytes that the server stores over all trials, with room for its index.
fn stored(load: Load) -> u64 {
    let set: u64 = (0..load.files)
        .map(|i| size(i, load.files) as u64 + (64 << 10))
        .sum();
    set * SETS * u64::from(load.trials) + (256 << 20)
}

/// Instances of one transfer, with their source files.
#[derive(Debug)]
struct Set {
    study: String,
    series: String,
    files: Vec<(InstanceKey, PathBuf, Arc<[u8]>)>,
}

impl Set {
    fn new(dir: &Path, prefix: String, count: u32) -> Self {
        let src = dir.join(prefix.replace('.', "_"));
        fs::create_dir(&src).expect("source directory");
        let files = (0..count)
            .map(|i| {
                let f = fixture::noise(&prefix, i + 1, size(i, count));
                let key = identify(Cursor::new(&f), u64::MAX)
                    .expect("a valid fixture")
                    .key;
                let p = src.join(format!("{}.dcm", i + 1));
                fs::write(&p, &f).expect("source file");
                (key, p, f.into())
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

    fn sources(&self) -> Vec<PathBuf> {
        self.files.iter().map(|(_, p, _)| p.clone()).collect()
    }

    fn series_dir(&self, mount: &Path) -> PathBuf {
        mount.join(format!("studies/{}/{}", self.study, self.series))
    }

    fn mounted(&self, mount: &Path) -> Vec<PathBuf> {
        let dir = self.series_dir(mount);
        self.files
            .iter()
            .map(|(k, _, _)| dir.join(format!("{}.dcm", k.instance)))
            .collect()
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
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("chmod");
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
            "\n{title}\nmedian (each trial in order)\n\n| Transfer | Files | MiB | MiB/s | files/s |\n| -- | --: | --: | -- | -- |\n"
        );
        for r in &self.0 {
            let mut sorted = r.secs.clone();
            sorted.sort_by(f64::total_cmp);
            let mid = sorted[sorted.len() / 2];
            #[allow(clippy::cast_precision_loss)]
            let (mib, files) = (r.bytes as f64 / MIB, f64::from(r.files));
            let rate = |n: f64| {
                let each: Vec<String> = r.secs.iter().map(|s| format!("{:.1}", n / s)).collect();
                format!("{:.1} ({})", n / mid, each.join(", "))
            };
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

fn cp(from: &[PathBuf], to: &Path) -> Command {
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

/// Deals `items` to `n` hands in turn, so that each hand gets the same mix of sizes.
fn deal<T: Clone>(items: &[T], n: usize) -> Vec<Vec<T>> {
    let mut hands = vec![Vec::new(); n.min(items.len())];
    for (i, x) in items.iter().enumerate() {
        let h = i % hands.len();
        hands[h].push(x.clone());
    }
    hands
}

/// Copies `sources` with `writers` parallel `cp` processes into the new directory `to`.
fn copied(sources: &[PathBuf], writers: usize, to: &Path) -> Duration {
    fs::create_dir(to).expect("target directory");
    let hands = deal(sources, writers);
    let start = Instant::now();
    let children: Vec<_> = hands
        .iter()
        .map(|h| cp(h, to).spawn().expect("cp runs"))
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
            tree: dicomfs::vfs::Options {
                limit: usize::try_from(self.load.files).expect("file count") + 10,
                ..base.tree
            },
            read_ahead: usize::try_from(self.load.read_ahead).expect("read-ahead window"),
            max_instance: 4096 << 20,
            ..base
        };
        dicomfs::mount(self.b.clone(), at, s, self.rt.handle().clone()).expect("mount")
    }

    fn trial(&mut self, work: &Path, t: u32) {
        let set = |n: u32| Set::new(work, format!("2.25.3000.{t}.{n}"), self.load.files);
        let (serial, parallel, direct, direct_parallel) = (set(1), set(2), set(3), set(4));

        let at = work.join("mnt");
        fs::create_dir(&at).expect("mount point");
        let m = self.mount(&at);
        let up = at.join("upload");
        let took = copied(&serial.sources(), 1, &up.join("serial"));
        self.report.add("upload, mount, cp", &serial, took);
        let took = copied(&parallel.sources(), WRITERS, &up.join("parallel"));
        self.report.add("upload, mount, 4 × cp", &parallel, took);
        self.store(&direct, 1, "upload, backend");
        self.store(&direct_parallel, WRITERS, "upload, backend, 4 tasks");
        m.unmount().expect("unmount");

        let m = self.mount(&at);
        for again in ["", " again"] {
            let to = work.join(format!("serial{again}"));
            let took = timed(&mut cp(&[serial.series_dir(&at)], &to));
            self.report
                .add(format!("download, mount, cp -r{again}"), &serial, took);
            serial.check(&to, self.same);
        }
        let to = work.join("parallel");
        let took = copied(&parallel.mounted(&at), WRITERS, &to);
        self.report.add("download, mount, 4 × cp", &parallel, took);
        parallel.check(&to, self.same);
        m.unmount().expect("unmount");
        self.fetch(&direct, 1, "download, backend");
        self.fetch(&direct_parallel, WRITERS, "download, backend, 4 tasks");
    }

    /// Stores the files of `s` through the backend alone, in `tasks` parallel tasks.
    fn store(&mut self, s: &Set, tasks: usize, what: &str) {
        let hands = deal(&s.files, tasks);
        let start = Instant::now();
        self.rt.block_on(async {
            let mut all = JoinSet::new();
            for files in hands {
                let b = self.b.clone();
                all.spawn(async move {
                    for (_, _, f) in files {
                        let item = identify(Cursor::new(&f), u64::MAX).expect("a valid fixture");
                        let mut src: &[u8] = &f;
                        b.store(&mut src, &item).await.expect("store");
                    }
                });
            }
            all.join_all().await;
        });
        self.report.add(what, s, start.elapsed());
    }

    /// Fetches the files of `s` through the backend alone, in `tasks` parallel tasks.
    fn fetch(&mut self, s: &Set, tasks: usize, what: &str) {
        let hands = deal(&s.files, tasks);
        let start = Instant::now();
        let read = self.rt.block_on(async {
            let mut all = JoinSet::new();
            for files in hands {
                let b = self.b.clone();
                all.spawn(async move {
                    let mut read = Vec::new();
                    for (k, _, f) in files {
                        let mut out = Vec::new();
                        b.fetch(&k, &mut out).await.expect("fetch");
                        read.push((k, out, f));
                    }
                    read
                });
            }
            all.join_all().await
        });
        self.report.add(what, s, start.elapsed());
        for (k, r, f) in read.into_iter().flatten() {
            assert!((self.same)(&r, &f), "{} differs", k.instance);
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
    let server = rt.block_on(Orthanc::start_in_memory(&[], stored(load)));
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
            "{name}: {} files of 100 KiB to 2 MiB, {} trials",
            load.files, load.trials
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
