//! The `dicomfs` command.

mod cli;

use std::{error::Error, io::Write, process::ExitCode, sync::Arc, time::SystemTime};

use clap::Parser;
use dicomfs::Settings;
use dicomfs::dicomweb::DicomWeb;
use dicomfs::dimse::{ConfigError, Dimse};
use dicomfs::domain::{Backend, SystemClock, Upload};
use dicomfs::vfs::Options;
use jiff::{ZonedDateTime, tz::TimeZone};
use tokio::{
    runtime::Runtime,
    signal::unix::{SignalKind, signal},
};
use tracing_subscriber::EnvFilter;

use crate::cli::{CacheCommand, Cli, Command, Env, MountArgs};

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,fuser=error".into()),
        )
        .init();
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

const LICENSE: &str = include_str!("../../../LICENSE");
/// Written by `scripts/third-party-notices.sh`.
const NOTICES: &str = include_str!("../../../THIRD-PARTY-NOTICES.txt");

fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    if cli.license {
        let mut out = std::io::stdout().lock();
        return match write!(out, "{LICENSE}\n{NOTICES}").and_then(|()| out.flush()) {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
            _ => Ok(()),
        };
    }
    let args = match cli.command.ok_or("give a command; see --help")? {
        Command::Mount(args) => *args,
        Command::Cache(CacheCommand::Clear { disk_cache }) => {
            dicomfs::cache::clear(&disk_cache)?;
            tracing::info!(at = %disk_cache.display(), "disk cache cleared");
            return Ok(());
        }
    };
    let rt = tokio::runtime::Runtime::new()?;
    let (backend, store) = backend(&args, &rt)?;
    let upload = if args.upload {
        Some(
            args.uploading
                .uploading(store, std::env::var_os("XDG_RUNTIME_DIR"))?,
        )
    } else {
        None
    };
    let settings = Settings {
        tree: Options {
            limit: args.listing_limit,
            years: args
                .date_range
                .clone()
                .unwrap_or(1990..=ZonedDateTime::now().year()),
            tz: args.timezone.clone().unwrap_or_else(TimeZone::system),
            mounted: SystemTime::now(),
            yaml: args.yaml.view(),
        },
        kernel_ttl: args.kernel_ttl,
        max_idle: args.max_idle_inodes,
        cache: args.cache.policy(),
        disk: args.cache.disk(),
        clock: Arc::new(SystemClock),
        upload,
        read_ahead: args.read_ahead,
        max_instance: args.max_instance_mb << 20,
    };
    let mut mount = dicomfs::mount(backend, &args.mountpoint, settings, rt.handle().clone())?;
    tracing::info!(at = %args.mountpoint.display(), "mounted");
    rt.block_on(async {
        let mut int = signal(SignalKind::interrupt())?;
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = int.recv() => {}
            _ = term.recv() => {}
            () = mount.ended() => {}
        }
        Ok::<_, std::io::Error>(())
    })?;
    mount.unmount()?;
    tracing::info!("unmounted");
    Ok(())
}

/// The backend as reader and as store of uploads.
type Server = (Arc<dyn Backend>, Arc<dyn Upload>);

fn backend(args: &MountArgs, rt: &Runtime) -> Result<Server, Box<dyn Error>> {
    let env = Env::read();
    if let Some(config) = args.server.dicomweb(&env)? {
        let b = Arc::new(DicomWeb::new(config)?);
        rt.block_on(b.prepare())?;
        if args.server.dimse_host.is_some() {
            tracing::warn!("the DIMSE settings are unused: DICOMweb has priority");
        }
        tracing::info!(backend = %b.id(), "using DICOMweb");
        return Ok((b.clone(), b));
    }
    if let Some(config) = args.server.dimse(&env)? {
        let b = Arc::new(Dimse::new(config).map_err(|e| match e {
            ConfigError::Insecure => format!(
                "{e}. The password comes from --password-file or DICOMFS_PASSWORD, the \
                 token from --token-file or DICOMFS_TOKEN; give --dimse-tls, or \
                 --allow-insecure-dimse to accept the risk"
            ),
            e => e.to_string(),
        })?);
        tracing::info!(backend = %b.id(), "using DIMSE");
        return Ok((b.clone(), b));
    }
    fake(args)
}

#[cfg(feature = "fake")]
fn fake(args: &MountArgs) -> Result<Server, Box<dyn Error>> {
    use dicomfs::testkit::{Archive, FakeBackend};
    if args.fake {
        let b = Arc::new(FakeBackend::new(Archive::standard()));
        return Ok((b.clone(), b));
    }
    Err("no backend selected; give --dicomweb-url, --dimse-host or --fake".into())
}

#[cfg(not(feature = "fake"))]
fn fake(_: &MountArgs) -> Result<Server, Box<dyn Error>> {
    Err("no backend selected; give --dicomweb-url or --dimse-host".into())
}
