//! Internal daemon launcher (`__shell-host`) and recorded shell command
//! history (`ansi history`).

use std::env;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::Path;

use super::args::{HistoryArgs, SharedArgs};
use super::inspect::open_dispatch;
use super::{CliError, session_backend_error, usage_error};
use ansi_frontend::{Projection, ShellCommandRecord};

/// Runs one internal `__shell-*` operation.
///
/// # Errors
///
/// Returns [`CliError`] when the arguments do not match the operation or
/// the operation itself fails.
pub(super) fn run_shell_control(command: &str, arguments: &[OsString]) -> Result<u8, CliError> {
    let mut values = Vec::new();
    for argument in arguments {
        values.push(
            argument
                .to_str()
                .ok_or_else(|| usage_error("shell metadata must be UTF-8"))?,
        );
    }
    match (command, values.as_slice()) {
        ("__shell-host", [workspace, database]) => {
            super::serve::run_child_host(Path::new(workspace), Path::new(database))
        }
        (_command, _arguments) => Err(usage_error("invalid internal shell operation")),
    }
}

fn shell_records(
    database: &Path,
    session: &str,
    after: u64,
) -> Result<Vec<ShellCommandRecord>, CliError> {
    let dispatch = open_dispatch(database)?;
    Projection::new(&dispatch)
        .shell_commands(session, after)
        .map_err(session_backend_error)
}

pub(super) fn run_history(args: HistoryArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    if let Some(address) = args.object {
        let dispatch = open_dispatch(&database)?;
        let object = dispatch
            .trace_object(&address)
            .map_err(session_backend_error)?
            .ok_or_else(|| usage_error(format!("no retained history object at {address}")))?;
        if object.schema != "ansi.shell_command.v1" && object.schema != "ansi.shell_output.v1" {
            return Err(usage_error(
                "the object is not a shell command or output record",
            ));
        }
        let mut output = io::stdout().lock();
        serde_json::to_writer_pretty(&mut output, &object).map_err(session_backend_error)?;
        writeln!(output)?;
        return Ok(0);
    }
    let session = args
        .session
        .or_else(|| env::var("ANSI_SESSION").ok())
        .filter(|session| !session.is_empty())
        .ok_or_else(|| usage_error("pass --session SESSION"))?;
    let records = shell_records(&database, &session, args.after)?;
    let mut output = io::stdout().lock();
    if args.json {
        serde_json::to_writer_pretty(&mut output, &records).map_err(session_backend_error)?;
        writeln!(output)?;
    } else {
        for record in records {
            writeln!(
                output,
                "{} {} {} [{}] {}\n  {}",
                record.cursor,
                record.actor,
                record.id,
                record
                    .exit_code
                    .map_or_else(|| record.outcome.clone(), |status| status.to_string()),
                record.cwd.display(),
                record.command
            )?;
        }
    }
    Ok(0)
}
