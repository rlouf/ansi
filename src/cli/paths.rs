//! Where a command finds its runtime database and its workspace, for every
//! command alike: an explicit flag, then the environment, then the default.

use std::path::{Path, PathBuf};

use super::{CliError, io_error, usage_error};

pub(super) fn database_path(explicit: Option<PathBuf>) -> Result<PathBuf, CliError> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(path) = std::env::var_os("ANSI_SESSION_STORE") {
        return Ok(PathBuf::from(path));
    }
    let Some(home) = std::env::var_os("HOME") else {
        return Err(usage_error(
            "HOME is not set; pass --session-store to choose the runtime database",
        ));
    };
    Ok(PathBuf::from(home).join(".ansi").join("ansi.sqlite"))
}

pub(super) fn canonical_workspace(path: Option<&Path>) -> Result<PathBuf, CliError> {
    let path = path.unwrap_or_else(|| Path::new("."));
    std::fs::canonicalize(path).map_err(|error| {
        io_error(format!(
            "could not resolve workspace {}: {error}",
            path.display()
        ))
    })
}
