//! Command-line interface.

use std::{
    ffi::OsString,
    fs,
    ops::RangeInclusive,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use dicomfs::dicomweb::{Auth, Config};
use dicomfs::dimse::Identity;
use dicomfs::domain::{ClientCert, Upload};
use dicomfs::vfs::yaml::{Bulk, Yaml};
use dicomfs::{DiskOptions, Policy, Uploading};
use jiff::{Span, SpanRelativeTo, tz::TimeZone};
use reqwest::Url;

#[derive(Debug, Parser)]
#[command(
    version,
    about,
    arg_required_else_help = true,
    args_conflicts_with_subcommands = true,
    after_help = "License: BSD-3-Clause, with third-party parts; `dicomfs --license` prints all notices."
)]
pub(crate) struct Cli {
    /// Prints the license of dicomfs and the licenses of the third-party code in it.
    #[arg(long)]
    pub(crate) license: bool,
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Mounts the archive until SIGINT or SIGTERM, read-only unless `--upload` is given.
    Mount(Box<MountArgs>),
    /// Manages the disk cache.
    #[command(subcommand)]
    Cache(CacheCommand),
}

#[derive(Debug, Subcommand)]
pub(crate) enum CacheCommand {
    /// Removes every file of the disk cache.
    Clear {
        /// Directory of the disk cache.
        #[arg(long)]
        disk_cache: PathBuf,
    },
}

#[derive(Debug, Args)]
pub(crate) struct MountArgs {
    /// Empty directory to mount at.
    pub(crate) mountpoint: PathBuf,
    /// Most records one listing shows.
    #[arg(long, default_value_t = 5000)]
    pub(crate) listing_limit: usize,
    /// Years in `dates/`, as FIRST..=LAST [default: 1990..=current year].
    #[arg(long, value_parser = years)]
    pub(crate) date_range: Option<RangeInclusive<i16>>,
    /// Zone of DICOM times without an offset, as an IANA name [default: system zone].
    #[arg(long, value_parser = zone)]
    pub(crate) timezone: Option<TimeZone>,
    /// How long the kernel keeps names and attributes, such as 60s or 5m.
    #[arg(long, default_value = "60s", value_parser = duration)]
    pub(crate) kernel_ttl: Duration,
    /// Most inode numbers kept for nodes the kernel holds no reference to.
    #[arg(long, default_value_t = 100_000)]
    pub(crate) max_idle_inodes: usize,
    /// Most files of a directory fetched ahead of a reader that opens them in order, as
    /// `cp -r` does; 0 turns read-ahead off.
    #[arg(long, default_value_t = 4)]
    pub(crate) read_ahead: usize,
    /// Largest DICOM file read from the server, in MiB (1 MiB = 1048576 bytes), from 1 to
    /// 4096; a larger file fails with EFBIG. The default is the 4 GiB limit of the 32-bit DICOM
    /// length fields. A file is held in memory while it is read.
    #[arg(long, default_value_t = 4096, value_parser = clap::value_parser!(u64).range(1..=4096))]
    pub(crate) max_instance_mb: u64,
    /// Shows `upload/`: files written there are stored on the server. Without it the mount is
    /// read-only.
    #[arg(long)]
    pub(crate) upload: bool,
    #[command(flatten)]
    pub(crate) uploading: UploadArgs,
    #[command(flatten)]
    pub(crate) server: ServerArgs,
    #[command(flatten)]
    pub(crate) cache: CacheArgs,
    #[command(flatten)]
    pub(crate) yaml: YamlArgs,
    /// Serves the built-in synthetic test archive.
    #[cfg(feature = "fake")]
    #[arg(long, conflicts_with_all = ["dicomweb_url", "dimse_host"])]
    pub(crate) fake: bool,
}

/// Memory cache. Validity periods run from the completion of the server answer.
#[derive(Debug, Args)]
#[command(next_help_heading = "Cache")]
pub(crate) struct CacheArgs {
    /// Validity of listings not scoped to one patient, study or series.
    #[arg(long, default_value = "2m", value_parser = duration)]
    global_ttl: Duration,
    /// Validity of scoped listings while their scope is active.
    #[arg(long, default_value = "1m", value_parser = duration)]
    active_ttl: Duration,
    /// Time without a change after which a scope is quiet.
    #[arg(long, default_value = "1h", value_parser = duration)]
    quiet_window: Duration,
    /// Validity of scoped listings while their scope is quiet.
    #[arg(long, default_value = "1h", value_parser = duration)]
    quiet_ttl: Duration,
    /// Most bytes kept in memory, such as 512MiB.
    #[arg(long, default_value = "512MiB", value_parser = bytes)]
    memory_max: u64,
    /// Largest single answer kept in memory; larger ones pass through.
    #[arg(long, default_value = "64MiB", value_parser = bytes)]
    memory_max_item: u64,
    /// Directory of the disk cache, which keeps content and quiet listings across mounts.
    /// Off without this flag. Only you may access it (chmod 700). The files are not
    /// encrypted: they hold patient data.
    #[arg(long)]
    disk_cache: Option<PathBuf>,
    /// Most bytes kept on disk.
    #[arg(long, default_value = "20GiB", value_parser = bytes)]
    disk_max: u64,
    /// Validity of instance content on disk, from its retrieval.
    #[arg(long, default_value = "30d", value_parser = duration)]
    disk_blob_ttl: Duration,
}

impl CacheArgs {
    pub(crate) fn disk(&self) -> Option<DiskOptions> {
        Some(DiskOptions {
            dir: self.disk_cache.clone()?,
            max: self.disk_max,
            blob_ttl: self.disk_blob_ttl,
        })
    }

    pub(crate) fn policy(&self) -> Policy {
        Policy {
            global_ttl: self.global_ttl,
            active_ttl: self.active_ttl,
            quiet_window: self.quiet_window,
            quiet_ttl: self.quiet_ttl,
            memory_max: self.memory_max,
            memory_max_item: self.memory_max_item,
        }
    }
}

/// Stores of the files written to `upload/`.
#[derive(Debug, Args)]
#[command(next_help_heading = "Upload")]
pub(crate) struct UploadArgs {
    /// Directory of the content of open files in `upload/`. Only you may access it
    /// (chmod 700). A tmpfs keeps patient data off the disk [default:
    /// `$XDG_RUNTIME_DIR/dicomfs`].
    #[arg(long = "upload-spool", requires = "upload")]
    spool: Option<PathBuf>,
    /// Largest file accepted in `upload/`, at most 4294967295 (4 GiB less 1 byte), the limit of
    /// the 32-bit DICOM length fields; each open file can use this much of the spool.
    #[arg(
        long = "upload-max-bytes",
        default_value_t = u32::MAX.into(),
        value_parser = upload_bytes,
        requires = "upload"
    )]
    max_bytes: u64,
    /// Most files stored at a time.
    #[arg(
        long = "upload-concurrency",
        default_value_t = 4,
        value_parser = clap::value_parser!(u16).range(1..),
        requires = "upload"
    )]
    concurrency: u16,
    /// Checks that each file in `upload/` is complete Part 10 DICOM before it is sent, and
    /// refuses other files with `EINVAL`. Without it, dicomfs reads only the identity of the
    /// file (its UIDs) and the server decides about the rest.
    #[arg(long = "verify-dcm-upload", requires = "upload")]
    verify: bool,
}

impl UploadArgs {
    /// The store settings for `to`. `runtime_dir` is the value of `XDG_RUNTIME_DIR`.
    pub(crate) fn uploading(
        &self,
        to: Arc<dyn Upload>,
        runtime_dir: Option<OsString>,
    ) -> Result<Uploading, String> {
        let spool = match (&self.spool, runtime_dir) {
            (Some(p), _) => p.clone(),
            (None, Some(d)) if !d.is_empty() => PathBuf::from(d).join("dicomfs"),
            (None, _) => {
                return Err(
                    "XDG_RUNTIME_DIR is not set; give the spool directory with --upload-spool"
                        .into(),
                );
            }
        };
        Ok(Uploading {
            to,
            spool,
            max_bytes: self.max_bytes,
            concurrency: self.concurrency.into(),
            verify: self.verify,
        })
    }
}

/// YAML view of the DICOM attributes, next to the `.dcm` files.
#[derive(Debug, Args)]
#[command(next_help_heading = "YAML view")]
pub(crate) struct YamlArgs {
    /// Shows `study.yaml`, `series.yaml` and one `.yaml` file per instance.
    #[arg(long)]
    yaml: bool,
    /// How binary values such as pixel data appear in instance YAML.
    #[arg(long, value_enum, default_value_t = BulkArg::Base64)]
    yaml_bulk: BulkArg,
    /// Largest binary value written as base64; a summary replaces larger ones.
    #[arg(long, default_value = "64MiB", value_parser = bytes)]
    yaml_max_inline: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BulkArg {
    /// The value as base64 text.
    Base64,
    /// Length and SHA-256 only.
    Summary,
    /// Only the value representation.
    Omit,
}

impl YamlArgs {
    pub(crate) fn view(&self) -> Option<Yaml> {
        let bulk = match self.yaml_bulk {
            BulkArg::Base64 => Bulk::Base64,
            BulkArg::Summary => Bulk::Summary,
            BulkArg::Omit => Bulk::Omit,
        };
        self.yaml.then_some(Yaml {
            bulk,
            inline: self.yaml_max_inline,
        })
    }
}

/// DICOMweb service or DIMSE peer. With both, dicomfs uses DICOMweb.
#[derive(Debug, Args)]
#[command(
    next_help_heading = "Server",
    group(ArgGroup::new("tls").multiple(true).args(["dicomweb_url", "dimse_tls"]))
)]
pub(crate) struct ServerArgs {
    /// Root of the DICOMweb service, such as `https://pacs.example/dicom-web`.
    #[arg(long)]
    pub(crate) dicomweb_url: Option<Url>,
    /// Host of the DIMSE peer, which must offer Study Root C-FIND and C-GET. Without
    /// `--dimse-tls`, DIMSE traffic is not encrypted: use it on trusted networks only.
    #[arg(long, requires = "called_ae")]
    pub(crate) dimse_host: Option<String>,
    /// Port of the DIMSE peer.
    #[arg(long, default_value_t = 104)]
    dimse_port: u16,
    /// Connects to the DIMSE peer with TLS (DICOM TLS, often on port 2762). The certificate
    /// of the peer must hold the name of `--dimse-host` and come from a system root or from
    /// `--ca-file`.
    #[arg(long, requires = "dimse_host")]
    dimse_tls: bool,
    /// AE title of the DIMSE peer.
    #[arg(long)]
    called_ae: Option<String>,
    /// AE title of dicomfs, which the DIMSE peer must know.
    #[arg(long, default_value = "DICOMFS")]
    calling_ae: String,
    /// File that holds the bearer token; DIMSE sends it as a JSON Web Token. Only its owner
    /// may read it (mode 0600 or stricter). Without this flag, `--username` and
    /// `--token-command`, the token comes from the environment variable `DICOMFS_TOKEN`.
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Program that prints a bearer token, and its arguments, separated by whitespace; no
    /// shell runs it. It runs before the mount, again when its token is 5 minutes old, and
    /// again when the server refuses the token. It must end within 60 seconds with status 0.
    #[arg(
        long,
        value_name = "PROGRAM ARGS",
        requires = "dicomweb_url",
        conflicts_with_all = ["token_file", "username", "password_file"]
    )]
    token_command: Option<String>,
    /// User name for HTTP Basic authentication or the DIMSE user identity. The password
    /// comes from `--password-file`, else from the environment variable `DICOMFS_PASSWORD`;
    /// without either, DIMSE sends the user name alone.
    #[arg(long, conflicts_with = "token_file")]
    username: Option<String>,
    /// File that holds the password of `--username`, without other text; one line end at
    /// its end is ignored. Only its owner may read it (mode 0600 or stricter).
    #[arg(long, requires = "username", conflicts_with = "token_file")]
    password_file: Option<PathBuf>,
    /// PEM file of certificate authorities to trust in addition to the system roots, for
    /// DICOMweb or `--dimse-tls`. Only you or root may write to it.
    #[arg(long, requires = "tls")]
    ca_file: Option<PathBuf>,
    /// PEM file with the certificate that dicomfs shows to a server that asks for one, and
    /// the certificates that sign it, for DICOMweb or `--dimse-tls`. Only you or root may
    /// write to it.
    #[arg(long, requires_all = ["client_key", "tls"])]
    client_cert: Option<PathBuf>,
    /// PEM file with the private key of `--client-cert`. Only its owner may read it (mode
    /// 0600 or stricter).
    #[arg(long, requires = "client_cert")]
    client_key: Option<PathBuf>,
    /// Limit of one search request (DIMSE: of association setup and of each wait for a
    /// message), and of each wait for data during a retrieve. A store fails when the server
    /// takes no data, or gives no answer after the last byte, for this long.
    #[arg(long, default_value = "30s", value_parser = duration)]
    request_timeout: Duration,
    /// Most bytes of one search response (DIMSE: of all matches of one C-FIND).
    #[arg(long, default_value = "64MiB", value_parser = bytes)]
    max_listing_bytes: u64,
    /// Allows plain http to hosts other than loopback. Patient data and the credentials then
    /// cross the network unencrypted.
    #[arg(long)]
    allow_insecure_http: bool,
    /// Allows a DIMSE password or token without `--dimse-tls` to hosts other than loopback.
    /// They then cross the network unencrypted.
    #[arg(long, requires = "dimse_host")]
    allow_insecure_dimse: bool,
}

impl ServerArgs {
    /// The DICOMweb settings, or `None` without a URL.
    pub(crate) fn dicomweb(&self, env: &Env) -> Result<Option<Config>, String> {
        let Some(url) = self.dicomweb_url.clone() else {
            return Ok(None);
        };
        Ok(Some(Config {
            url,
            auth: self.auth(env)?,
            timeout: self.request_timeout,
            max_listing_bytes: self.max_listing_bytes,
            allow_insecure_http: self.allow_insecure_http,
            ca: self.ca()?,
            client_cert: self.client_cert()?,
        }))
    }

    fn ca(&self) -> Result<Option<Vec<u8>>, String> {
        self.ca_file
            .as_deref()
            .map(|p| public_file(p, "CA file"))
            .transpose()
    }

    fn client_cert(&self) -> Result<Option<ClientCert>, String> {
        let (Some(cert), Some(key)) = (&self.client_cert, &self.client_key) else {
            return Ok(None);
        };
        Ok(Some(ClientCert::new(
            public_file(cert, "client certificate")?,
            private_file(key, "client key")?.into_bytes(),
        )))
    }

    /// The credentials of the flags, else of the environment.
    fn auth(&self, env: &Env) -> Result<Option<Auth>, String> {
        if let Some(c) = &self.token_command {
            return Auth::command(c).map(Some).map_err(|e| e.to_string());
        }
        if let Some(user) = &self.username {
            let password = match &self.password_file {
                Some(p) => private_file(p, "password file")?,
                None => env.password.clone().ok_or(
                    "--username needs a password, in --password-file or in DICOMFS_PASSWORD",
                )?,
            };
            return Auth::basic(user, line(&password))
                .map(Some)
                .map_err(|e| e.to_string());
        }
        let token = match &self.token_file {
            Some(p) => Some(private_file(p, "token file")?),
            None => env.token.clone().filter(|t| !t.trim().is_empty()),
        };
        token
            .map(|t| Auth::bearer(&t))
            .transpose()
            .map_err(|e| e.to_string())
    }

    /// The DIMSE user identity of the flags, else of the environment.
    fn identity(&self, env: &Env) -> Result<Option<Identity>, String> {
        if let Some(user) = &self.username {
            let password = match &self.password_file {
                Some(p) => Some(private_file(p, "password file")?),
                None => env.password.clone(),
            };
            return Ok(Some(match password {
                Some(p) => Identity::Password {
                    user: user.clone(),
                    password: line(&p).to_owned(),
                },
                None => Identity::User(user.clone()),
            }));
        }
        if let Some(p) = &self.token_file {
            let token = private_file(p, "token file")?;
            return Ok(Some(Identity::Jwt(token.trim().to_owned())));
        }
        Ok(env
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| Identity::Jwt(t.to_owned())))
    }

    /// The DIMSE settings, or `None` without a host.
    pub(crate) fn dimse(&self, env: &Env) -> Result<Option<dicomfs::dimse::Config>, String> {
        let Some(host) = self.dimse_host.clone() else {
            return Ok(None);
        };
        let tls = if self.dimse_tls {
            Some(dicomfs::dimse::Tls {
                ca: self.ca()?,
                client_cert: self.client_cert()?,
            })
        } else {
            None
        };
        Ok(Some(dicomfs::dimse::Config {
            host,
            port: self.dimse_port,
            called: self.called_ae.clone().unwrap_or_default(),
            calling: self.calling_ae.clone(),
            timeout: self.request_timeout,
            max_listing_bytes: self.max_listing_bytes,
            keep: dicomfs::dimse::KEEP,
            tls,
            identity: self.identity(env)?,
            allow_insecure: self.allow_insecure_dimse,
        }))
    }
}

/// Secrets from the environment of dicomfs.
#[derive(Default)]
pub(crate) struct Env {
    /// `DICOMFS_TOKEN`
    pub(crate) token: Option<String>,
    /// `DICOMFS_PASSWORD`
    pub(crate) password: Option<String>,
}

impl Env {
    pub(crate) fn read() -> Self {
        Self {
            token: std::env::var("DICOMFS_TOKEN").ok(),
            password: std::env::var("DICOMFS_PASSWORD").ok(),
        }
    }
}

/// `s` without one line end at its end.
fn line(s: &str) -> &str {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_suffix('\r').unwrap_or(s)
}

/// Reads a file of secrets, such as a `token file`, that only its owner can read.
fn private_file(p: &Path, what: &str) -> Result<String, String> {
    let err = |e: std::io::Error| format!("cannot read the {what} {}: {e}", p.display());
    let m = fs::metadata(p).map_err(err)?;
    if !m.is_file() || m.mode() & 0o077 != 0 || m.uid() != nix::unistd::getuid().as_raw() {
        return Err(format!(
            "the {what} {} must be a regular file of yours that only you can read \
             (chmod 600)",
            p.display()
        ));
    }
    fs::read_to_string(p).map_err(err)
}

/// Reads a file, such as a `CA file`, that no other user can change.
fn public_file(p: &Path, what: &str) -> Result<Vec<u8>, String> {
    let err = |e: std::io::Error| format!("cannot read the {what} {}: {e}", p.display());
    let m = fs::metadata(p).map_err(err)?;
    let me = nix::unistd::getuid().as_raw();
    if !m.is_file() || m.mode() & 0o022 != 0 || (m.uid() != me && m.uid() != 0) {
        return Err(format!(
            "the {what} {} must be a regular file of yours or root's that no other user \
             can write (chmod go-w)",
            p.display()
        ));
    }
    fs::read(p).map_err(err)
}

fn bytes(s: &str) -> Result<u64, String> {
    let err = || format!("expected a byte count with an optional KiB, MiB, GiB or TiB: {s}");
    let digits = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(digits);
    let n: u64 = n.parse().map_err(|_| err())?;
    let shift = match unit {
        "" | "B" => 0,
        "KiB" => 10,
        "MiB" => 20,
        "GiB" => 30,
        "TiB" => 40,
        _ => return Err(err()),
    };
    n.checked_mul(1 << shift).ok_or_else(err)
}

fn upload_bytes(s: &str) -> Result<u64, String> {
    let n = bytes(s)?;
    if n > u32::MAX.into() {
        return Err(format!("at most 4294967295 (4 GiB less 1 byte): {s}"));
    }
    Ok(n)
}

fn years(s: &str) -> Result<RangeInclusive<i16>, String> {
    let err = || format!("expected FIRST..=LAST with FIRST <= LAST, such as 1990..=2026: {s}");
    let (a, b) = s.split_once("..=").ok_or_else(err)?;
    let (a, b): (i16, i16) = (a.parse().map_err(|_| err())?, b.parse().map_err(|_| err())?);
    if a > b || !(1..=9999).contains(&a) || b > 9999 {
        return Err(err());
    }
    Ok(a..=b)
}

fn zone(s: &str) -> Result<TimeZone, String> {
    TimeZone::get(s).map_err(|e| e.to_string())
}

/// A duration with units up to days and weeks, such as 90s, 1h 30m or 30d. A day is 24 hours.
fn duration(s: &str) -> Result<Duration, String> {
    let span: Span = s.parse().map_err(|e: jiff::Error| e.to_string())?;
    let d = span
        .to_duration(SpanRelativeTo::days_are_24_hours())
        .map_err(|e| e.to_string())?;
    Duration::try_from(d).map_err(|_| format!("negative duration: {s}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn year_ranges_are_inclusive_and_ordered() {
        assert_eq!(years("1990..=2026"), Ok(1990..=2026));
        assert_eq!(years("2024..=2024"), Ok(2024..=2024));
        assert!(years("2026..=1990").is_err());
        assert!(years("1990..2026").is_err());
        assert!(years("0..=2026").is_err());
    }

    #[test]
    fn durations_use_units() {
        assert_eq!(duration("60s"), Ok(Duration::from_secs(60)));
        assert_eq!(duration("1h 30m"), Ok(Duration::from_mins(90)));
        assert_eq!(duration("30d"), Ok(Duration::from_hours(720)));
        assert!(duration("-5s").is_err());
        assert!(duration("60").is_err());
        assert!(duration("1mo").is_err(), "months differ in length");
    }

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(bytes("1000"), Ok(1000));
        assert_eq!(bytes("7B"), Ok(7));
        assert_eq!(bytes("64MiB"), Ok(64 << 20));
        assert_eq!(bytes("2TiB"), Ok(2 << 40));
        assert!(bytes("64MB").is_err());
        assert!(bytes("MiB").is_err());
        assert!(bytes("-1").is_err());
        assert!(bytes("20000000TiB").is_err());
    }

    fn parse(args: &[&str]) -> Command {
        Cli::try_parse_from([&["dicomfs"], args].concat())
            .expect("parses")
            .command
            .expect("a command")
    }

    fn mount(extra: &[&str]) -> MountArgs {
        let Command::Mount(m) = parse(&[&["mount", "/mnt"], extra].concat()) else {
            panic!("a mount command");
        };
        *m
    }

    #[test]
    fn the_mount_is_read_only_unless_upload_is_given() {
        assert!(!mount(&[]).upload);
        assert!(mount(&["--upload"]).upload);
    }

    #[test]
    fn the_instance_limit_is_whole_mib_from_1_to_4096() {
        assert_eq!(mount(&[]).max_instance_mb, 4096);
        assert_eq!(mount(&["--max-instance-mb=64"]).max_instance_mb, 64);
        for bad in ["0", "4097", "1.5", "64MiB"] {
            let flag = format!("--max-instance-mb={bad}");
            assert!(
                Cli::try_parse_from(["dicomfs", "mount", "/m", &flag]).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_upload_limit_is_at_most_4_gib_less_1_byte() {
        let max = |v: &str| {
            Cli::try_parse_from([
                "dicomfs",
                "mount",
                "/m",
                "--upload",
                &format!("--upload-max-bytes={v}"),
            ])
        };
        for (ok, bytes) in [("4294967295", u32::MAX.into()), ("1GiB", 1 << 30)] {
            let Some(Command::Mount(m)) = max(ok).expect("parses").command else {
                panic!("a mount command");
            };
            assert_eq!(m.uploading.max_bytes, bytes, "{ok}");
        }
        for bad in ["4GiB", "4294967296", "1TiB"] {
            assert!(max(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn upload_flags_need_upload() {
        for flag in [
            "--upload-spool=/s",
            "--upload-max-bytes=1MiB",
            "--upload-concurrency=2",
            "--verify-dcm-upload",
        ] {
            let alone = Cli::try_parse_from(["dicomfs", "mount", "/mnt", flag]);
            assert!(alone.is_err(), "{flag} without --upload");
            let with = Cli::try_parse_from(["dicomfs", "mount", "/mnt", "--upload", flag]);
            assert!(with.is_ok(), "{flag} with --upload");
        }
        let zero = [
            "dicomfs",
            "mount",
            "/mnt",
            "--upload",
            "--upload-concurrency=0",
        ];
        assert!(Cli::try_parse_from(zero).is_err(), "no store could run");
    }

    #[test]
    fn the_spool_is_in_the_runtime_directory_unless_given() {
        let to: Arc<dyn Upload> = Arc::new(dicomfs::testkit::FakeBackend::new(
            dicomfs::testkit::Archive::standard(),
        ));
        let run = Some(OsString::from("/run/user/7"));
        let u = mount(&["--upload"]).uploading;
        let defaults = u.uploading(Arc::clone(&to), run.clone()).expect("spool");
        assert_eq!(defaults.spool, Path::new("/run/user/7/dicomfs"));
        assert_eq!(defaults.max_bytes, (4 << 30) - 1);
        assert_eq!(defaults.concurrency, 4);
        assert!(!defaults.verify, "the server decides by default");
        assert!(u.uploading(Arc::clone(&to), None).is_err());
        assert!(u.uploading(Arc::clone(&to), Some(OsString::new())).is_err());

        let u = mount(&[
            "--upload",
            "--upload-spool=/s",
            "--upload-max-bytes=5",
            "--upload-concurrency=9",
            "--verify-dcm-upload",
        ])
        .uploading;
        let given = u.uploading(to, None).expect("spool given");
        assert_eq!(given.spool, Path::new("/s"));
        assert_eq!((given.max_bytes, given.concurrency), (5, 9));
        assert!(given.verify);
    }

    #[test]
    fn cache_defaults_are_the_policy_defaults() {
        let args = mount(&[]);
        assert_eq!(args.cache.policy(), Policy::default());
        assert_eq!(args.cache.disk(), None, "the disk cache is off by default");
    }

    #[test]
    fn cache_flags_set_the_policy() {
        let args = mount(&[
            "--global-ttl=5s",
            "--active-ttl=6s",
            "--quiet-window=7s",
            "--quiet-ttl=8s",
            "--memory-max=9KiB",
            "--memory-max-item=10",
        ]);
        let secs = Duration::from_secs;
        assert_eq!(
            args.cache.policy(),
            Policy {
                global_ttl: secs(5),
                active_ttl: secs(6),
                quiet_window: secs(7),
                quiet_ttl: secs(8),
                memory_max: 9 << 10,
                memory_max_item: 10,
            }
        );
    }

    #[test]
    fn disk_flags_set_the_disk_cache() {
        let on = mount(&["--disk-cache=/c"]).cache.disk();
        assert_eq!(
            on,
            Some(DiskOptions {
                dir: "/c".into(),
                max: 20 << 30,
                blob_ttl: Duration::from_hours(720),
            })
        );
        let set = mount(&["--disk-cache=/c", "--disk-max=1GiB", "--disk-blob-ttl=2d"]);
        let set = set.cache.disk().expect("on");
        assert_eq!((set.max, set.blob_ttl), (1 << 30, Duration::from_hours(48)));
        let Command::Cache(CacheCommand::Clear { disk_cache }) =
            parse(&["cache", "clear", "--disk-cache=/c"])
        else {
            panic!("a cache clear command");
        };
        assert_eq!(disk_cache, PathBuf::from("/c"));
    }

    #[test]
    fn yaml_flags_set_the_view() {
        assert_eq!(mount(&[]).yaml.view(), None, "off by default");
        assert_eq!(
            mount(&["--yaml"]).yaml.view(),
            Some(Yaml {
                bulk: Bulk::Base64,
                inline: 64 << 20,
            })
        );
        let set = mount(&["--yaml", "--yaml-bulk=omit", "--yaml-max-inline=1KiB"]);
        assert_eq!(
            set.yaml.view(),
            Some(Yaml {
                bulk: Bulk::Omit,
                inline: 1 << 10,
            })
        );
        assert_eq!(
            mount(&["--yaml", "--yaml-bulk=summary"])
                .yaml
                .view()
                .map(|y| y.bulk),
            Some(Bulk::Summary)
        );
        assert!(Cli::try_parse_from(["dicomfs", "mount", "/m", "--yaml-bulk=raw"]).is_err());
    }

    fn server(extra: &[&str]) -> ServerArgs {
        mount(extra).server
    }

    fn secret(mode: u32) -> tempfile::NamedTempFile {
        use std::{io::Write, os::unix::fs::PermissionsExt};
        let mut f = tempfile::NamedTempFile::new().expect("temp file");
        f.write_all(b"s3cret\n").expect("write");
        fs::set_permissions(f.path(), fs::Permissions::from_mode(mode)).expect("chmod");
        f
    }

    fn env(token: Option<&str>, password: Option<&str>) -> Env {
        Env {
            token: token.map(Into::into),
            password: password.map(Into::into),
        }
    }

    fn auth(args: &[&str], env: &Env) -> Result<Option<Auth>, String> {
        let mut all = vec!["--dicomweb-url=https://pacs.test/web"];
        all.extend_from_slice(args);
        Ok(server(&all).dicomweb(env)?.expect("configured").auth)
    }

    fn bearer(token: &str) -> Auth {
        Auth::bearer(token).expect("valid")
    }

    fn basic(user: &str, password: &str) -> Auth {
        Auth::basic(user, password).expect("valid")
    }

    #[test]
    fn the_token_comes_from_a_private_file_or_the_environment() {
        let both = env(Some("x"), Some("y"));
        assert!(server(&[]).dicomweb(&both).expect("valid").is_none());
        assert_eq!(auth(&[], &both), Ok(Some(bearer("x"))));
        assert_eq!(auth(&[], &env(Some(" "), None)), Ok(None));
        assert_eq!(auth(&[], &Env::default()), Ok(None));

        let private = secret(0o600);
        let flag = format!("--token-file={}", private.path().display());
        assert_eq!(auth(&[&flag], &both), Ok(Some(bearer("s3cret"))));

        let shared = secret(0o640);
        let flag = format!("--token-file={}", shared.path().display());
        let e = auth(&[&flag], &both).expect_err("readable");
        assert!(e.contains("token file") && e.contains("chmod 600"), "{e}");
        assert!(!e.contains("s3cret"), "{e}");
    }

    #[test]
    fn the_password_comes_from_a_private_file_or_the_environment() {
        let both = env(Some("x"), Some("y"));
        assert_eq!(auth(&["--username=u"], &both), Ok(Some(basic("u", "y"))));

        let private = secret(0o600);
        let flag = format!("--password-file={}", private.path().display());
        assert_eq!(
            auth(&["--username=u", &flag], &both),
            Ok(Some(basic("u", "s3cret"))),
            "the file has priority, and its line end is not part of the password"
        );

        let e = auth(&["--username=u"], &env(Some("x"), None)).expect_err("no password");
        assert!(e.contains("DICOMFS_PASSWORD"), "{e}");
        let e = auth(&["--username=a:b"], &both).expect_err("colon");
        assert!(e.contains("colon"), "{e}");

        let shared = secret(0o604);
        let flag = format!("--password-file={}", shared.path().display());
        let e = auth(&["--username=u", &flag], &both).expect_err("readable");
        assert!(
            e.contains("password file") && e.contains("chmod 600"),
            "{e}"
        );
        assert!(!e.contains("s3cret"), "{e}");
    }

    #[test]
    fn the_token_command_replaces_the_environment() {
        let both = env(Some("x"), Some("y"));
        let want = Auth::command("get-token --scope a").expect("valid");
        assert_eq!(
            auth(&["--token-command= get-token  --scope a"], &both),
            Ok(Some(want))
        );
        let e = auth(&["--token-command= "], &both).expect_err("empty");
        assert!(e.contains("empty"), "{e}");
    }

    #[test]
    fn credential_flags_exclude_each_other() {
        let url = "--dicomweb-url=https://pacs.test/web";
        for args in [
            &[url, "--username=u", "--token-file=/t"][..],
            &[url, "--password-file=/p"],
            &[url, "--token-file=/t", "--password-file=/p"],
            &[url, "--token-command=t", "--token-file=/t"],
            &[url, "--token-command=t", "--username=u"],
            &[
                "--dimse-host=pacs.test",
                "--called-ae=PACS",
                "--token-command=t",
            ],
        ] {
            let mut all = vec!["dicomfs", "mount", "/m"];
            all.extend_from_slice(args);
            assert!(Cli::try_parse_from(all).is_err(), "{args:?}");
        }
    }

    #[test]
    fn line_ends_are_removed_once() {
        for (s, want) in [
            ("p", "p"),
            ("p\n", "p"),
            ("p\r\n", "p"),
            ("p\n\n", "p\n"),
            (" p ", " p "),
        ] {
            assert_eq!(line(s), want, "{s:?}");
        }
    }

    #[test]
    fn the_ca_file_is_read_unless_others_can_write_it() {
        let url = "--dicomweb-url=https://pacs.test/web";
        let c = server(&[url]).dicomweb(&Env::default()).expect("valid");
        assert_eq!(c.expect("configured").ca, None);

        let readable = secret(0o644);
        let flag = format!("--ca-file={}", readable.path().display());
        let c = server(&[url, &flag])
            .dicomweb(&Env::default())
            .expect("valid");
        assert_eq!(c.expect("configured").ca.as_deref(), Some(&b"s3cret\n"[..]));

        for mode in [0o664, 0o646] {
            let writable = secret(mode);
            let flag = format!("--ca-file={}", writable.path().display());
            let e = server(&[url, &flag])
                .dicomweb(&Env::default())
                .expect_err("writable");
            assert!(e.contains("go-w"), "{mode:o}: {e}");
        }
        let e = server(&[url, "--ca-file=/nonexistent/ca.pem"])
            .dicomweb(&Env::default())
            .expect_err("missing");
        assert!(e.contains("cannot read the CA file"), "{e}");
    }

    #[test]
    fn the_client_key_must_be_private() {
        let url = "--dicomweb-url=https://pacs.test/web";
        let cert = secret(0o644);
        let cert_flag = format!("--client-cert={}", cert.path().display());
        let key = secret(0o600);
        let key_flag = format!("--client-key={}", key.path().display());
        let c = server(&[url, &cert_flag, &key_flag])
            .dicomweb(&Env::default())
            .expect("valid")
            .expect("configured");
        assert_eq!(
            c.client_cert,
            Some(ClientCert::new(b"s3cret\n".to_vec(), b"s3cret\n".to_vec()))
        );

        let shared = secret(0o640);
        let flag = format!("--client-key={}", shared.path().display());
        let e = server(&[url, &cert_flag, &flag])
            .dicomweb(&Env::default())
            .expect_err("readable key");
        assert!(e.contains("client key") && e.contains("chmod 600"), "{e}");
        let writable = secret(0o664);
        let flag = format!("--client-cert={}", writable.path().display());
        let e = server(&[url, &flag, &key_flag])
            .dicomweb(&Env::default())
            .expect_err("writable certificate");
        assert!(
            e.contains("client certificate") && e.contains("go-w"),
            "{e}"
        );

        for args in [
            &[url, "--client-cert=/c"][..],
            &[url, "--client-key=/k"],
            &[
                "--dimse-host=pacs.test",
                "--called-ae=PACS",
                "--client-cert=/c",
                "--client-key=/k",
            ],
            &["--dimse-host=pacs.test", "--called-ae=PACS", "--ca-file=/c"],
            &["--ca-file=/c"],
            &["--dimse-tls"],
        ] {
            let mut all = vec!["dicomfs", "mount", "/m"];
            all.extend_from_slice(args);
            assert!(Cli::try_parse_from(all).is_err(), "{args:?}");
        }
    }

    #[test]
    fn dimse_tls_reads_the_certificate_files() {
        let peer = ["--dimse-host=pacs.test", "--called-ae=PACS"];
        let c = server(&peer)
            .dimse(&Env::default())
            .expect("valid")
            .expect("configured");
        assert_eq!(c.tls, None);

        let ca = secret(0o644);
        let ca_flag = format!("--ca-file={}", ca.path().display());
        let cert = secret(0o644);
        let cert_flag = format!("--client-cert={}", cert.path().display());
        let key = secret(0o600);
        let key_flag = format!("--client-key={}", key.path().display());
        let tls = server(&[
            peer[0],
            peer[1],
            "--dimse-tls",
            &ca_flag,
            &cert_flag,
            &key_flag,
        ])
        .dimse(&Env::default())
        .expect("valid")
        .expect("configured")
        .tls;
        let want = dicomfs::dimse::Tls {
            ca: Some(b"s3cret\n".to_vec()),
            client_cert: Some(ClientCert::new(b"s3cret\n".to_vec(), b"s3cret\n".to_vec())),
        };
        assert_eq!(tls, Some(want));
        let tls = server(&[peer[0], peer[1], "--dimse-tls"])
            .dimse(&Env::default())
            .expect("valid")
            .expect("configured")
            .tls;
        assert_eq!(tls, Some(dicomfs::dimse::Tls::default()));

        let shared = secret(0o640);
        let flag = format!("--client-key={}", shared.path().display());
        let e = server(&[peer[0], peer[1], "--dimse-tls", &cert_flag, &flag])
            .dimse(&Env::default())
            .expect_err("readable key");
        assert!(e.contains("client key") && e.contains("chmod 600"), "{e}");
    }

    fn identity(args: &[&str], env: &Env) -> Result<Option<Identity>, String> {
        let mut all = vec!["--dimse-host=pacs.test", "--called-ae=PACS"];
        all.extend_from_slice(args);
        Ok(server(&all).dimse(env)?.expect("configured").identity)
    }

    #[test]
    fn the_dimse_identity_comes_from_the_same_flags_and_environment() {
        let password = |u: &str, p: &str| {
            Some(Identity::Password {
                user: u.into(),
                password: p.into(),
            })
        };
        let jwt = |t: &str| Some(Identity::Jwt(t.into()));
        let both = env(Some(" x\n"), Some("y\n"));
        assert_eq!(identity(&[], &Env::default()), Ok(None));
        assert_eq!(identity(&[], &env(Some(" "), Some("y"))), Ok(None));
        assert_eq!(identity(&[], &both), Ok(jwt("x")));
        assert_eq!(
            identity(&["--username=ana"], &both),
            Ok(password("ana", "y"))
        );
        assert_eq!(
            identity(&["--username=ana"], &env(Some("x"), None)),
            Ok(Some(Identity::User("ana".into())))
        );

        let private = secret(0o600);
        let flag = format!("--password-file={}", private.path().display());
        assert_eq!(
            identity(&["--username=ana", &flag], &both),
            Ok(password("ana", "s3cret"))
        );
        let flag = format!("--token-file={}", private.path().display());
        assert_eq!(identity(&[&flag], &both), Ok(jwt("s3cret")));

        let shared = secret(0o640);
        let flag = format!("--token-file={}", shared.path().display());
        let e = identity(&[&flag], &both).expect_err("readable");
        assert!(e.contains("token file") && e.contains("chmod 600"), "{e}");
    }

    #[test]
    fn insecure_dimse_is_allowed_only_on_request() {
        let peer = ["--dimse-host=pacs.test", "--called-ae=PACS"];
        let c = server(&peer).dimse(&Env::default()).expect("valid");
        assert!(!c.expect("configured").allow_insecure);
        let c = server(&[peer[0], peer[1], "--allow-insecure-dimse"])
            .dimse(&Env::default())
            .expect("valid");
        assert!(c.expect("configured").allow_insecure);
        let lone = ["dicomfs", "mount", "/m", "--allow-insecure-dimse"];
        assert!(Cli::try_parse_from(lone).is_err());
    }

    #[test]
    fn server_flags_set_the_client() {
        let c = server(&[
            "--dicomweb-url=http://pacs.test/web",
            "--request-timeout=5s",
            "--max-listing-bytes=1MiB",
            "--allow-insecure-http",
        ])
        .dicomweb(&Env::default())
        .expect("valid")
        .expect("configured");
        assert_eq!(c.timeout, Duration::from_secs(5));
        assert_eq!(c.max_listing_bytes, 1 << 20);
        assert!(c.allow_insecure_http);
        assert!(c.auth.is_none());
    }

    #[test]
    fn dimse_flags_set_the_peer() {
        assert_eq!(
            server(&[]).dimse(&Env::default()).map(|c| c.is_none()),
            Ok(true)
        );
        let c = server(&["--dimse-host=pacs.test", "--called-ae=PACS"])
            .dimse(&Env::default())
            .expect("valid")
            .expect("configured");
        assert_eq!(
            (
                c.host.as_str(),
                c.port,
                c.called.as_str(),
                c.calling.as_str()
            ),
            ("pacs.test", 104, "PACS", "DICOMFS")
        );
        let c = server(&[
            "--dimse-host=127.0.0.1",
            "--dimse-port=11112",
            "--called-ae=PACS",
            "--calling-ae=ME",
            "--request-timeout=5s",
            "--max-listing-bytes=1MiB",
        ])
        .dimse(&Env::default())
        .expect("valid")
        .expect("configured");
        assert_eq!((c.port, c.calling.as_str()), (11112, "ME"));
        assert_eq!(
            (c.timeout, c.max_listing_bytes),
            (Duration::from_secs(5), 1 << 20)
        );
        assert!(
            Cli::try_parse_from(["dicomfs", "mount", "/m", "--dimse-host=pacs.test"]).is_err(),
            "the server's AE title is required"
        );
    }

    #[cfg(feature = "fake")]
    #[test]
    fn the_fake_archive_excludes_servers() {
        for server in [
            "--dicomweb-url=http://localhost/web",
            "--dimse-host=localhost",
        ] {
            let args = ["dicomfs", "mount", "/m", "--fake", "--called-ae=X", server];
            assert!(Cli::try_parse_from(args).is_err(), "{server}");
        }
    }

    #[test]
    fn zones_are_iana_names() {
        assert!(zone("Europe/Budapest").is_ok());
        assert!(zone("Mars/Olympus").is_err());
    }

    #[test]
    fn the_interface_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
