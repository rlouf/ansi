#![warn(missing_docs)]
//! An inspectable agent over a durable runtime, driven from the shell.
//!
//! The binary is the product: `ansi` runs one turn in the current workspace,
//! every turn becomes a queue item on a session in the shared journal, and
//! `ansi show` replays any turn, request, or session exactly as it
//! was. The runtime that runs the turns also runs scheduled and event-driven
//! agents, in this process or behind `ansi runtime serve`.
//!
//! The crate exposes the layers that shape that product: [`interpreter`] is
//! the boundary a user interface talks to, [`host`] runs sessions on the
//! runtime, and `ui` renders a turn in the terminal. The terminal frontend,
//! `ui` and the command line, is the default `tui` feature; without it the
//! crate is the headless host and interpreter. [`runtime_main`] is the
//! `ansi-runtime` binary's body, for a crate that builds the runtime itself.

pub use ansi_host as host;
pub use ansi_interpreter as interpreter;
#[cfg(feature = "tui")]
pub use ansi_ui as ui;

#[cfg(feature = "tui")]
pub use ansi_cli::run_coding_cli;

#[cfg(feature = "tui")]
mod cli;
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

/// Runs the `ansi-runtime` binary: foreground, detached and session-only
/// runtimes, and the local command handlers behind the `ansi` CLI.
///
/// The binary's body lives here so that another crate can build the same
/// runtime with something configured first. A crate that links a policy
/// engine calls [`host::configure_call_guard`], stops if that fails, then
/// calls this, from a binary it names `ansi-runtime` and installs beside
/// `ansi`. Reads the process arguments and returns the process exit code.
///
/// See `examples/guarded_runtime.rs` for a complete binary.
pub fn runtime_main() -> ExitCode {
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
