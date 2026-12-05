//! Offline restore owns the database lease exclusively, just like a live runtime.
use super::{CliError, io_error, session_backend_error};
use ansi_dispatch::Dispatch;
use std::{
    fs::File,
    io::{self, BufReader},
    path::Path,
};
pub(super) fn import_journal(database: &Path, input: Option<&Path>) -> Result<u8, CliError> {
    use ansi_host::runtime_services::{RuntimeLease, RuntimeLifecycleErrorKind, RuntimePaths};

    let paths = RuntimePaths::for_database(database)?;
    std::fs::create_dir_all(paths.state_dir()).map_err(|error| {
        io_error(format!(
            "cannot create runtime directory {}: {error}",
            paths.state_dir().display()
        ))
    })?;
    let _lease = match RuntimeLease::acquire(paths) {
        Ok(lease) => lease,
        Err(error) if error.kind() == RuntimeLifecycleErrorKind::LeaseHeld => {
            return Err(session_backend_error(format!(
                "cannot import into {}: a runtime is actively serving this database; run `ansi runtime stop` first",
                database.display()
            )));
        }
        Err(error) => return Err(session_backend_error(error)),
    };
    let from_file = input.filter(|path| path.as_os_str() != "-");
    let file = match from_file {
        Some(path) => Some(
            File::open(path)
                .map_err(|error| io_error(format!("could not open {}: {error}", path.display())))?,
        ),
        None => None,
    };
    if let Some(parent) = database.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            io_error(format!(
                "could not create directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    let mut dispatch = Dispatch::open(database).map_err(session_backend_error)?;
    let count = match file {
        Some(file) => {
            let mut reader = BufReader::new(file);
            dispatch
                .import_journal(&mut reader)
                .map_err(session_backend_error)?
        }
        None => {
            let stdin = io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            dispatch
                .import_journal(&mut reader)
                .map_err(session_backend_error)?
        }
    };
    let noun = if count == 1 { "entry" } else { "entries" };
    eprintln!("imported {count} journal {noun}");
    Ok(0)
}
