//! Command-line interface.

use std::{ops::RangeInclusive, path::PathBuf, time::Duration};

use clap::{Args, Parser, Subcommand};
use jiff::{SignedDuration, tz::TimeZone};

#[derive(Debug, Parser)]
#[command(version, about)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Mounts the archive read-only until SIGINT or SIGTERM.
    Mount(MountArgs),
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
    /// Serves the built-in synthetic test archive.
    #[cfg(feature = "fake")]
    #[arg(long)]
    pub(crate) fake: bool,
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

fn duration(s: &str) -> Result<Duration, String> {
    let d: SignedDuration = s.parse().map_err(|e: jiff::Error| e.to_string())?;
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
        assert!(duration("-5s").is_err());
        assert!(duration("60").is_err());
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
