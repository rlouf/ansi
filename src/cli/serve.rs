use clap::Args;
/// Options for serving a workspace.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Override `[ninep].bind` for this runtime (no authentication or TLS).
    #[arg(long, value_name = "ADDRESS:PORT")]
    pub listen: Option<std::net::SocketAddr>,
}

/// Options for restarting the runtime.
#[derive(Debug, Args)]
pub struct RestartArgs {
    /// Show what the restart would do to the store and to running work, and change nothing.
    #[arg(long)]
    pub check: bool,
    /// Print the check as JSON instead of text.
    #[arg(long, requires = "check", help_heading = "Output")]
    pub json: bool,
    /// How long to wait for running turns to reach a boundary before they are interrupted, such as 30s, 10m or 1h.
    #[arg(
        long,
        value_name = "DURATION",
        default_value = "5m",
        value_parser = parse_wait,
        conflicts_with_all = ["now", "check"]
    )]
    pub within: std::time::Duration,
    /// Interrupt running turns at once instead of waiting for a turn boundary.
    #[arg(long, conflicts_with = "check")]
    pub now: bool,
    /// Restart with another executable: a directory that contains ansi-runtime, or the path of ansi-runtime.
    #[arg(long, value_name = "PATH")]
    pub with: Option<std::path::PathBuf>,
    /// Go back to the release before the one that serves the store, from its kept executables.
    #[arg(long, conflicts_with = "with")]
    pub previous: bool,
    /// With --previous, start the release on the snapshot of the journal when it cannot read the store. The store as it is moves to one side.
    #[arg(long, requires = "previous", conflicts_with = "check")]
    pub from_snapshot: bool,
}

/// Parses a wait such as `30s`, `10m` or `1h`.
fn parse_wait(value: &str) -> Result<std::time::Duration, String> {
    let unit = value
        .chars()
        .last()
        .ok_or_else(|| "give a duration such as 30s, 10m or 1h".to_owned())?;
    let seconds_per_unit = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        _ => return Err(format!("{value:?} needs a unit: s, m or h")),
    };
    let count: u64 = value[..value.len() - 1]
        .parse()
        .map_err(|_error| format!("{value:?} is not a whole number followed by s, m or h"))?;
    count
        .checked_mul(seconds_per_unit)
        .map(std::time::Duration::from_secs)
        .ok_or_else(|| format!("{value:?} is too long"))
}

#[cfg(test)]
mod tests {
    use super::parse_wait;
    use std::time::Duration;

    #[test]
    fn a_wait_takes_a_whole_number_and_a_unit() {
        assert_eq!(parse_wait("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_wait("10m"), Ok(Duration::from_secs(600)));
        assert_eq!(parse_wait("1h"), Ok(Duration::from_secs(3600)));
        assert_eq!(parse_wait("0s"), Ok(Duration::ZERO));
        for refused in ["", "10", "m", "1.5m", "-1s", "10 m", "5d"] {
            assert!(parse_wait(refused).is_err(), "{refused:?}");
        }
    }
}
