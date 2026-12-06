//! Owns foreground, detached and session-only runtimes.
#[cfg(feature = "tui")]
mod cli;
#[cfg(feature = "tui")]
use ansi_interpreter as interpreter;
#[cfg(feature = "tui")]
use ansi_ui as ui;
mod import;
mod prepare;
mod serve;

use ansi_host::{
    LocalServer, ProjectRevision,
    runtime_services::{RuntimeOwnerMode, RuntimePaths},
};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::ExitCode;

type CliError = Box<dyn std::error::Error>;

fn main() -> ExitCode {
    #[cfg(feature = "tui")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("local-cli")) {
        let mut args: Vec<_> = std::env::args_os().skip(2).collect();
        if args.is_empty() {
            return ExitCode::from(2);
        }
        args[0] = "ansi".into();
        return cli::run_coding_cli(args);
    }
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<u8, CliError> {
    let mut args = std::env::args_os().skip(1);
    let operation = args.next().ok_or("missing runtime operation")?;
    let args: Vec<_> = args.map(std::path::PathBuf::from).collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    match (operation.to_str(), args.as_slice()) {
        (Some("prepare-session"), []) => prepare::session(),
        (Some("discover"), [database]) => {
            serde_json::to_writer(io::stdout(), &ansi_frontend::served_socket(database)?)?;
            Ok(0)
        }
        (Some("import"), [database]) => import::import_journal(database, None),
        (Some("import"), [database, input]) => import::import_journal(database, Some(input)),
        (Some("local"), [workspace, database]) => local(workspace, database),
        (Some("prepare-oci"), [kernel, initrd, source, target]) => {
            runtime.block_on(ansi_host::vm::prepare_oci_rootfs(
                kernel.clone(),
                initrd.clone(),
                source.clone(),
                target.clone(),
            ))?;
            Ok(0)
        }
        (Some("__shell-host"), [workspace, database]) => {
            nix::unistd::setsid()?;
            runtime.block_on(serve::serve(
                workspace.canonicalize()?,
                RuntimePaths::for_database(database)?,
                RuntimeOwnerMode::Detached,
                None,
            ))
        }
        (Some("serve"), [workspace, database, listen @ ..]) if listen.len() <= 1 => {
            let listen = match listen.first() {
                Some(address) => Some(
                    address
                        .to_str()
                        .ok_or("invalid listener address")?
                        .parse()?,
                ),
                None => None,
            };
            runtime.block_on(serve::serve(
                workspace.canonicalize()?,
                RuntimePaths::for_database(database)?,
                RuntimeOwnerMode::Foreground,
                listen,
            ))
        }
        (_operation, _arguments) => Err("invalid runtime operation".into()),
    }
}

fn local(workspace: &Path, database: &Path) -> Result<u8, CliError> {
    let mut parent = io::stdin().lock();
    let mut line = String::new();
    parent.read_line(&mut line)?;
    let revision: ProjectRevision = serde_json::from_str(&line)?;
    if revision.project_root() != workspace.canonicalize()? {
        return Err("session revision does not match the workspace".into());
    }
    let server = LocalServer::start(workspace, database, revision)?;
    writeln!(io::stdout().lock(), "ready")?;
    // EOF also releases the lease if the frontend exits without unwinding.
    io::copy(&mut parent, &mut io::sink())?;
    server.shutdown()?;
    Ok(0)
}

fn session_backend_error(error: impl std::fmt::Display) -> CliError {
    error.to_string().into()
}
fn io_error(error: impl std::fmt::Display) -> CliError {
    format!("terminal I/O failed: {error}").into()
}
