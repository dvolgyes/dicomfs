//! The `dicomfs` command.

mod cli;

use std::{error::Error, process::ExitCode, sync::Arc, time::SystemTime};

use clap::Parser;
use dicomfs::Settings;
use dicomfs_core::{Backend, SystemClock, Upload};
use dicomfs_dicomweb::DicomWeb;
use dicomfs_dimse::Dimse;
use dicomfs_vfs::Options;
use jiff::{ZonedDateTime, tz::TimeZone};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

use crate::cli::{CacheCommand, Cli, Command, MountArgs};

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

fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    let args = match cli.command {
        Command::Mount(args) => *args,
        Command::Cache(CacheCommand::Clear { disk_cache }) => {
            dicomfs_cache::clear(&disk_cache)?;
            tracing::info!(at = %disk_cache.display(), "disk cache cleared");
            return Ok(());
        }
    };
    let (backend, store) = backend(&args)?;
    let upload = match (args.upload, store) {
        (false, _) => None,
        (true, Some(to)) => Some(
            args.uploading
                .uploading(to, std::env::var_os("XDG_RUNTIME_DIR"))?,
        ),
        (true, None) => {
            return Err("this backend cannot store files yet; mount it without --upload".into());
        }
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
    };
    let rt = tokio::runtime::Runtime::new()?;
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

/// The backend that reads, and the one that stores uploads if it can.
type Server = (Arc<dyn Backend>, Option<Arc<dyn Upload>>);

fn backend(args: &MountArgs) -> Result<Server, Box<dyn Error>> {
    let dimse = args.server.dimse();
    if let Some(config) = args.server.dicomweb(std::env::var("DICOMFS_TOKEN").ok())? {
        let b = Arc::new(DicomWeb::new(config)?);
        if dimse.is_some() {
            tracing::warn!("the DIMSE settings are unused: DICOMweb has priority");
        }
        tracing::info!(backend = %b.id(), "using DICOMweb");
        return Ok((b.clone(), Some(b)));
    }
    if let Some(config) = dimse {
        let b = Dimse::new(config)?;
        tracing::info!(backend = %b.id(), "using DIMSE");
        return Ok((Arc::new(b), None));
    }
    fake(args)
}

#[cfg(feature = "fake")]
fn fake(args: &MountArgs) -> Result<Server, Box<dyn Error>> {
    use dicomfs_testkit::{Archive, FakeBackend};
    if args.fake {
        let b = Arc::new(FakeBackend::new(Archive::standard()));
        return Ok((b.clone(), Some(b)));
    }
    Err("no backend selected; give --dicomweb-url, --dimse-host or --fake".into())
}

#[cfg(not(feature = "fake"))]
fn fake(_: &MountArgs) -> Result<Server, Box<dyn Error>> {
    Err("no backend selected; give --dicomweb-url or --dimse-host".into())
}
