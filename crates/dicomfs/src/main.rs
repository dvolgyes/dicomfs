//! The `dicomfs` command.

mod cli;

use std::{error::Error, process::ExitCode, sync::Arc, time::SystemTime};

use clap::Parser;
use dicomfs::Settings;
use dicomfs_core::{Backend, SystemClock};
use dicomfs_vfs::Options;
use jiff::{ZonedDateTime, tz::TimeZone};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

use crate::cli::{Cli, Command, MountArgs};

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
    let Command::Mount(args) = cli.command;
    let backend = backend(&args)?;
    let settings = Settings {
        tree: Options {
            limit: args.listing_limit,
            years: args
                .date_range
                .clone()
                .unwrap_or(1990..=ZonedDateTime::now().year()),
            tz: args.timezone.clone().unwrap_or_else(TimeZone::system),
            mounted: SystemTime::now(),
        },
        kernel_ttl: args.kernel_ttl,
        max_idle: args.max_idle_inodes,
        cache: args.cache.policy(),
        clock: Arc::new(SystemClock),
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

#[cfg(feature = "fake")]
fn backend(args: &MountArgs) -> Result<Arc<dyn Backend>, Box<dyn Error>> {
    use dicomfs_testkit::{Archive, FakeBackend};
    if args.fake {
        return Ok(Arc::new(FakeBackend::new(Archive::standard())));
    }
    Err("no backend selected; use --fake".into())
}

#[cfg(not(feature = "fake"))]
fn backend(_: &MountArgs) -> Result<Arc<dyn Backend>, Box<dyn Error>> {
    Err("this build has no backend; build with the `fake` feature to try the test archive".into())
}
