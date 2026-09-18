//! The operations the integrated zsh calls back into `ansi` for: binding a
//! shell to a session, recording what the person ran, exporting the agent's
//! commands into shell history, leasing plugin programs, and launching the
//! bridge and the child executor.
//!
//! The shell reaches them as hidden `__shell-*` commands so that its
//! integration script never depends on the public command line.

use std::env;
use std::ffi::OsString;
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ansi_dispatch::Dispatch;
use clap::{CommandFactory, FromArgMatches};

use super::args::{Cli, CliSessionArgs, HistoryArgs, SharedArgs};
use super::entry::{protect_root_command_typos, reject_run_options};
use super::inspect::open_dispatch;
use super::session::served_socket;
use super::{CliError, session_backend_error, usage_error};
use crate::host::{Backend, Projection, ShellCommandRecord};
use crate::ui::terminal::{MAX_STDIN_BYTES, zsh};

const JOB_EXECUTOR_SCRIPT: &str = include_str!("shell/executor.bash");

/// How long a shell waits for a busy runtime to record its binding at the prompt.
const BINDING_TIMEOUT: Duration = Duration::from_millis(250);
/// How long the detached retry keeps trying to land a binding.
const BINDING_RETRY_WINDOW: Duration = Duration::from_secs(120);
/// How long each retry waits for the runtime.
const BINDING_RETRY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the retry pauses between attempts.
const BINDING_RETRY_PAUSE: Duration = Duration::from_secs(2);
/// The exit code that tells the shell no runtime is serving, so plugins stay unleased.
const NO_RUNTIME_SERVING: u8 = 3;

/// Runs one `__shell-*` operation the integrated zsh invoked.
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
        ("__shell-executor", [terminal, completion, source]) => {
            exec_child_command(terminal, completion, source)
        }
        ("__shell-new", arguments) => rotate_session(arguments),
        ("__shell-bind", [database, workspace, selected]) => {
            bind_shell(Path::new(database), Path::new(workspace), selected)
        }
        ("__shell-bind-retry", [database, session, workspace]) => {
            retry_binding(Path::new(database), session, Path::new(workspace))
        }
        ("__shell-lease", [database, session, pid]) => lease_plugins(database, session, pid),
        ("__shell-release", [database, lease_id]) => release_plugins(database, lease_id),
        ("__shell-record", [database, session, id, cwd, started, status, completed]) => {
            record_command(
                Path::new(database),
                session,
                id,
                cwd,
                started,
                status,
                completed,
            )
        }
        ("__shell-history", [database, session, after]) => {
            export_history(Path::new(database), session, after)
        }
        (_command, _arguments) => Err(usage_error("invalid internal shell operation")),
    }
}

/// Replaces this process with a bash that runs `source` as the child's shell
/// command on `terminal`, writing the exit status to `completion`.
fn exec_child_command(terminal: &str, completion: &str, source: &str) -> Result<u8, CliError> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;

    nix::unistd::setsid().map_err(io::Error::from)?;
    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(terminal)?;
    rustix::process::ioctl_tiocsctty(&terminal).map_err(io::Error::from)?;
    let stderr = rustix::io::dup(io::stderr()).map_err(io::Error::from)?;
    nix::fcntl::fcntl(
        &stderr,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
    )
    .map_err(io::Error::from)?;
    let error = std::process::Command::new("/bin/bash")
        .args([
            "--noprofile",
            "--norc",
            "-i",
            "-c",
            JOB_EXECUTOR_SCRIPT,
            "ansi-executor",
            source,
        ])
        .env("ANSI_EXECUTOR_STATUS", completion)
        .env("ANSI_EXECUTOR_STDERR_FD", stderr.as_raw_fd().to_string())
        .stdin(terminal.try_clone()?)
        .stderr(terminal)
        .exec();
    Err(error.into())
}

/// Starts a fresh session for the shell that ran `ansi --new`, and tells the
/// shell whether a prompt followed so it can run that prompt next.
fn rotate_session(arguments: &[&str]) -> Result<u8, CliError> {
    let mut argv = vec!["ansi"];
    argv.extend_from_slice(arguments);
    let matches = Cli::command()
        .try_get_matches_from(argv)
        .map_err(|error| usage_error(error.to_string()))?;
    let cli = Cli::from_arg_matches(&matches).map_err(|error| usage_error(error.to_string()))?;
    protect_root_command_typos(&cli, arguments.contains(&"--"))?;
    if cli.command.is_some() {
        reject_run_options(&cli.session)?;
    }
    if !cli.session.persistence.new_session || cli.session.shell_session.is_none() {
        return Err(usage_error("session rotation requires an integrated shell"));
    }
    if cli.session.prompt.is_none()
        && (cli.session.max_steps.is_some()
            || cli.session.agent.is_some()
            || cli.session.model.is_some()
            || cli.session.instructions.is_some()
            || cli.session.jsonl)
    {
        return Err(usage_error("turn options with --new require a prompt"));
    }
    let _guard = shell_turn_lock(&cli.session, &cli.shared)?;
    let database = cli.shared.database()?;
    let workspace = cli.shared.workspace()?;
    bind_shell(&database, &workspace, "")?;
    println!("{}", zsh::new_session_reply(cli.session.prompt.as_deref()));
    Ok(0)
}

/// Binds the shell to `selected`, or to a new session when it is empty, and
/// prints the zsh assignments that name the binding.
fn bind_shell(database: &Path, workspace: &Path, selected: &str) -> Result<u8, CliError> {
    let mut workspace = std::fs::canonicalize(workspace)?;
    let session = if selected.is_empty() {
        format!("session-{}", uuid::Uuid::new_v4().simple())
    } else {
        let dispatch = Dispatch::open_read_only(database).map_err(session_backend_error)?;
        let bindings = Projection::new(&dispatch)
            .shell_bindings()
            .map_err(session_backend_error)?;
        if let Some(existing) = bindings.get(selected) {
            workspace = existing.clone();
        } else {
            let turns = Projection::new(&dispatch)
                .first_turns()
                .map_err(session_backend_error)?;
            let revision = turns
                .get(selected)
                .and_then(|turn| turn.project_revision())
                .ok_or_else(|| {
                    usage_error("explicit binding requires an existing full session ID")
                })?;
            let revisions = super::inspect::revision_store(database);
            let revision = revisions
                .load(revision)
                .map_err(session_backend_error)?
                .ok_or_else(|| {
                    usage_error("the selected session's project revision is unavailable")
                })?;
            workspace = revision.project_root().to_path_buf();
        }
        selected.to_owned()
    };
    if let Err(error) = record_shell_fact(
        database,
        &ShellFact::Bind {
            session: session.clone(),
            workspace: workspace.clone(),
        },
        BINDING_TIMEOUT,
    ) {
        let retry = std::process::Command::new(std::env::current_exe()?)
            .arg("__shell-bind-retry")
            .arg(database)
            .arg(&session)
            .arg(&workspace)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if retry.is_err() {
            return Err(error);
        }
    }
    let binding = uuid::Uuid::new_v4().simple().to_string();
    println!(
        "{}",
        zsh::binding_assignments(&session, &workspace, &binding)
    );
    Ok(0)
}

/// Lands a binding event that a busy runtime refused at the prompt; the
/// binding is idempotent, so a detached retry can take its time.
fn retry_binding(database: &Path, session: &str, workspace: &Path) -> Result<u8, CliError> {
    let fact = ShellFact::Bind {
        session: session.to_owned(),
        workspace: workspace.to_path_buf(),
    };
    let deadline = std::time::Instant::now() + BINDING_RETRY_WINDOW;
    loop {
        if record_shell_fact(database, &fact, BINDING_RETRY_TIMEOUT).is_ok()
            || std::time::Instant::now() >= deadline
        {
            return Ok(0);
        }
        std::thread::sleep(BINDING_RETRY_PAUSE);
    }
}

/// Leases the plugin programs for one shell and prints the zsh assignments
/// that put them on its path. Exits 3 when no runtime is serving.
fn lease_plugins(database: &str, session: &str, pid: &str) -> Result<u8, CliError> {
    let pid: u32 = pid
        .parse()
        .map_err(|_error| usage_error("the shell pid must be a number"))?;
    let paths = crate::host::runtime_services::RuntimePaths::for_database(database)?;
    if !super::serve::lease_is_held(&paths).map_err(session_backend_error)? {
        return Ok(NO_RUNTIME_SERVING);
    }
    let client = crate::host::RootClient::attach(paths.socket()).map_err(session_backend_error)?;
    let reply = client
        .call(
            "plugins/lease",
            &serde_json::json!({"session": session, "pid": pid}),
        )
        .map_err(session_backend_error)?;
    let (Some(lease_id), Some(path)) = (reply["lease_id"].as_str(), reply["path"].as_str()) else {
        return Ok(NO_RUNTIME_SERVING);
    };
    let file: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)
        .map_err(|error| session_backend_error(format!("lease file: {error}")))?;
    let (Some(socket), Some(token), Some(bin)) = (
        file["socket"].as_str(),
        file["token"].as_str(),
        file["path"].as_str(),
    ) else {
        return Err(session_backend_error("lease file: missing fields"));
    };
    println!("{}", zsh::lease_assignments(socket, token, lease_id, bin));
    Ok(0)
}

fn release_plugins(database: &str, lease_id: &str) -> Result<u8, CliError> {
    let paths = crate::host::runtime_services::RuntimePaths::for_database(database)?;
    if !super::serve::lease_is_held(&paths).unwrap_or(false) {
        return Ok(0);
    }
    if let Ok(client) = crate::host::RootClient::attach(paths.socket()) {
        let _released = client.call(
            "plugins/release",
            &serde_json::json!({"lease_id": lease_id}),
        );
    }
    Ok(0)
}

/// Records one command the person ran, reading its source from stdin.
fn record_command(
    database: &Path,
    session: &str,
    id: &str,
    cwd: &str,
    started: &str,
    status: &str,
    completed: &str,
) -> Result<u8, CliError> {
    let mut command = String::new();
    let limit = u64::try_from(MAX_STDIN_BYTES).unwrap_or(u64::MAX);
    io::stdin()
        .take(limit.saturating_add(1))
        .read_to_string(&mut command)?;
    if command.len() > MAX_STDIN_BYTES || command.contains('\0') {
        return Err(usage_error(
            "shell command exceeds 1 MiB or contains a NUL byte",
        ));
    }
    let record = command_record(session, id, cwd, started, status, completed, command)?;
    record_shell_fact(
        database,
        &ShellFact::Command(Box::new(record)),
        BINDING_TIMEOUT,
    )?;
    Ok(0)
}

/// One state of a command the person ran, as the shell reports it: a
/// status of `-` means the command was submitted and has not completed.
fn command_record(
    session: &str,
    id: &str,
    cwd: &str,
    started: &str,
    status: &str,
    completed: &str,
    command: String,
) -> Result<ShellCommandRecord, CliError> {
    let exit_code = if status == "-" {
        None
    } else {
        Some(
            status
                .parse()
                .map_err(|error| usage_error(format!("invalid status: {error}")))?,
        )
    };
    Ok(ShellCommandRecord {
        cursor: 0,
        object_id: None,
        id: id.to_owned(),
        actor: "human".to_owned(),
        session: session.to_owned(),
        run_id: None,
        tool_call_id: None,
        output_object_id: None,
        command,
        cwd: PathBuf::from(cwd),
        started_ms: started
            .parse()
            .map_err(|error| usage_error(format!("invalid start time: {error}")))?,
        completed_ms: if exit_code.is_some() {
            Some(
                completed
                    .parse()
                    .map_err(|error| usage_error(format!("invalid completion time: {error}")))?,
            )
        } else {
            None
        },
        exit_code,
        outcome: if exit_code.is_some() {
            "completed"
        } else {
            "submitted"
        }
        .to_owned(),
        executed: true,
    })
}

/// Streams the agent's completed commands after `after` as NUL-separated
/// cursor, id, and source triples, ending with `done`.
fn export_history(database: &Path, session: &str, after: &str) -> Result<u8, CliError> {
    let after = after
        .parse()
        .map_err(|error| usage_error(format!("invalid cursor: {error}")))?;
    let records = shell_records(database, session, after)?;
    let mut completed = Vec::new();
    for record in &records {
        if record.actor != "agent" || !record.executed || record.completed_ms.is_none() {
            continue;
        }
        completed.push((record.cursor, record.id.as_str(), record.command.as_str()));
    }
    zsh::write_history_export(&mut io::stdout().lock(), completed)?;
    Ok(0)
}

pub(super) fn shell_turn_lock(
    args: &CliSessionArgs,
    shared: &SharedArgs,
) -> Result<Option<std::fs::File>, CliError> {
    let Some(session) = args.shell_session.as_deref() else {
        return Ok(None);
    };
    let database = shared.database()?;
    let dispatch = Dispatch::open_read_only(&database).map_err(session_backend_error)?;
    if !Projection::new(&dispatch)
        .shell_bindings()
        .map_err(session_backend_error)?
        .contains_key(session)
    {
        return Err(usage_error(
            "shell continuation does not name a registered binding",
        ));
    }
    let key = blake3::hash(session.as_bytes()).to_hex();
    let directory = database.parent().unwrap_or_else(|| Path::new("."));
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(format!("shell-{key}.lock")))?;
    fs2::FileExt::try_lock_exclusive(&lock).map_err(|error| {
        usage_error(format!("shell session is already running a turn: {error}"))
    })?;
    Ok(Some(lock))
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

/// One fact the integrated shell states about its session.
enum ShellFact {
    /// The shell is bound to the session in this workspace.
    Bind { session: String, workspace: PathBuf },
    /// One state of a command the shell ran.
    Command(Box<ShellCommandRecord>),
}

/// States `fact` through the runtime's session `ctl`, waiting at most
/// `deadline` for a reply; a runtime is started when none serves. The
/// runtime is the store's only writer.
fn record_shell_fact(
    database: &Path,
    fact: &ShellFact,
    deadline: Duration,
) -> Result<(), CliError> {
    if let Some(parent) = database.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let socket = match served_socket(database)? {
        Some(socket) => socket,
        None => super::serve::ensure_runtime(&fact_workspace(database, fact)?, database)?,
    };
    let backend = Backend::attach_with_timeout(&socket, deadline).map_err(session_backend_error)?;
    match fact {
        ShellFact::Bind { session, workspace } => backend.bind_shell(session, workspace),
        ShellFact::Command(record) => backend.record_command(&record.session, record),
    }
    .map_err(session_backend_error)
}

/// The workspace a runtime serves for `fact`: a binding names its own, and
/// a command's is the one its shell was bound to.
fn fact_workspace(database: &Path, fact: &ShellFact) -> Result<PathBuf, CliError> {
    match fact {
        ShellFact::Bind { workspace, .. } => Ok(workspace.clone()),
        ShellFact::Command(record) => {
            if !database.exists() {
                return Err(usage_error("the shell is not bound to a session"));
            }
            let dispatch = Dispatch::open_read_only(database).map_err(session_backend_error)?;
            Projection::new(&dispatch)
                .shell_bindings()
                .map_err(session_backend_error)?
                .remove(&record.session)
                .ok_or_else(|| usage_error("the shell is not bound to a session"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_submitted_until_its_status_arrives() {
        let submitted =
            command_record("s", "human-1", "/w", "10", "-", "-", "exit 7".into()).unwrap();
        assert_eq!(submitted.outcome, "submitted");
        assert_eq!(submitted.completed_ms, None);
        assert_eq!(submitted.exit_code, None);
        assert!(submitted.executed);
        let completed =
            command_record("s", "human-1", "/w", "10", "7", "20", "exit 7".into()).unwrap();
        assert_eq!(completed.outcome, "completed");
        assert_eq!(completed.completed_ms, Some(20));
        assert_eq!(completed.exit_code, Some(7));
        assert_eq!(completed.cwd, PathBuf::from("/w"));
        assert!(command_record("s", "human-1", "/w", "ten", "-", "-", String::new()).is_err());
        assert!(command_record("s", "human-1", "/w", "10", "x", "20", String::new()).is_err());
    }
}
