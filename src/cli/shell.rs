//! The operations the integrated zsh calls back into `ansi` for: binding a
//! shell to a session, recording what the person ran, exporting the agent's
//! commands into shell history, leasing plugin programs, and launching the
//! bridge and the job executor.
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
use clap_complete::Shell;

use super::args::{Cli, CliSessionArgs, HistoryArgs, InitArgs, SharedArgs};
use super::entry::{completion_script, protect_root_command_typos, reject_run_options};
use super::inspect::open_dispatch;
use super::session::served_socket;
use super::{CliError, session_backend_error, usage_error};
use crate::host::{
    Backend, Projection, ShellCommandRecord, shell_binding_event, shell_command_event,
};
use crate::ui::terminal::MAX_STDIN_BYTES;

const ZSH_INTEGRATION: &str = include_str!("shell/integration.zsh");
const JOB_EXECUTOR_SCRIPT: &str = include_str!("shell/executor.bash");

/// How long tab completion waits for job candidates before giving up.
const COMPLETION_TIMEOUT: Duration = Duration::from_millis(150);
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

pub(super) fn run_init(args: InitArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let executable = env::current_exe()?;
    let workspace = shared.workspace()?;
    let database = std::path::absolute(shared.database()?)?;
    let selected = args.session.unwrap_or_default();
    let script = ZSH_INTEGRATION
        .replace(
            "@EXECUTABLE@",
            &shell_words::quote(&executable.to_string_lossy()),
        )
        .replace(
            "@DATABASE@",
            &shell_words::quote(&database.to_string_lossy()),
        )
        .replace(
            "@WORKSPACE@",
            &shell_words::quote(&workspace.to_string_lossy()),
        )
        .replace("@SESSION@", &shell_words::quote(&selected));
    let result = io::stdout()
        .write_all(script.as_bytes())
        .and_then(|()| io::stdout().write_all(&completion_script(Shell::Zsh)));
    if let Err(error) = result
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(error.into());
    }
    Ok(0)
}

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
        ("__shell-complete-jobs", [database]) => complete_jobs(database),
        ("__shell-host", [workspace, database]) => {
            super::serve::run_job_host(Path::new(workspace), Path::new(database))
        }
        ("__shell-bridge", [database, workspace, session]) => {
            super::bridge::run_shell_bridge(Path::new(database), Path::new(workspace), session)
        }
        ("__shell-kick", []) => kick_line_editor(b'\r'),
        ("__shell-kick", [byte]) => {
            let byte = byte
                .parse::<u8>()
                .map_err(|_error| usage_error("the key must be a byte value"))?;
            kick_line_editor(byte)
        }
        ("__shell-executor", [terminal, completion, source]) => {
            exec_job_command(terminal, completion, source)
        }
        ("__shell-new", arguments) => rotate_session(arguments),
        ("__shell-bind", [database, workspace, selected]) => {
            bind_shell(Path::new(database), Path::new(workspace), selected)
        }
        ("__shell-bind-retry", [database, event]) => retry_binding(Path::new(database), event),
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

fn complete_jobs(database: &str) -> Result<u8, CliError> {
    let database = if database.is_empty() {
        None
    } else {
        Some(PathBuf::from(database))
    };
    let Ok(database) = super::inspect::database_path(database) else {
        return Ok(0);
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _sent = sender.send(super::inspect::job_candidates(&database));
    });
    if let Ok(Ok(candidates)) = receiver.recv_timeout(COMPLETION_TIMEOUT) {
        let mut stdout = io::stdout().lock();
        for (id, description) in candidates {
            write!(stdout, "{id}\0{description}\0")?;
        }
    }
    Ok(0)
}

fn kick_line_editor(byte: u8) -> Result<u8, CliError> {
    crate::ui::terminal::kick_terminal(byte)?;
    Ok(0)
}

/// Replaces this process with a bash that runs `source` as the job's shell
/// command on `terminal`, writing the exit status to `completion`.
fn exec_job_command(terminal: &str, completion: &str, source: &str) -> Result<u8, CliError> {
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
    let has_prompt = cli.session.prompt.is_some();
    if !has_prompt
        && (cli.session.max_steps.is_some()
            || cli.session.agent.is_some()
            || cli.session.model.is_some()
            || cli.session.instructions.is_some()
            || cli.session.jsonl
            || cli.session.persistence.local
            || cli.session.persistence.attach.is_some())
    {
        return Err(usage_error("turn options with --new require a prompt"));
    }
    let _guard = shell_turn_lock(&cli.session, &cli.shared)?;
    let database = cli.shared.database()?;
    let workspace = cli.shared.workspace()?;
    bind_shell(&database, &workspace, "")?;
    println!("ansi_new_prompt={}", u8::from(has_prompt));
    Ok(0)
}

/// Binds the shell to `selected`, or to a new session when it is empty, and
/// prints the zsh assignments that name the binding.
fn bind_shell(database: &Path, workspace: &Path, selected: &str) -> Result<u8, CliError> {
    let mut workspace = std::fs::canonicalize(workspace)?;
    let session = if selected.is_empty() {
        format!("session-{}", uuid::Uuid::new_v4().simple())
    } else {
        let dispatch = Dispatch::open(database).map_err(session_backend_error)?;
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
    let event = shell_binding_event(&session, &workspace, chrono::Utc::now().timestamp_millis());
    if let Err(error) = append_shell_event(database, event.clone()) {
        let retry = std::process::Command::new(std::env::current_exe()?)
            .arg("__shell-bind-retry")
            .arg(database)
            .arg(serde_json::to_string(&event).map_err(session_backend_error)?)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if retry.is_err() {
            return Err(error);
        }
    }
    println!(
        "typeset -g _ANSI_SESSION={} _ANSI_WORKSPACE={} _ANSI_BINDING={}",
        shell_words::quote(&session),
        shell_words::quote(&workspace.to_string_lossy()),
        uuid::Uuid::new_v4().simple()
    );
    Ok(0)
}

/// Lands a binding event that a busy runtime refused at the prompt; the
/// binding is idempotent, so a detached retry can take its time.
fn retry_binding(database: &Path, event: &str) -> Result<u8, CliError> {
    let event: ansi_journal::Event =
        serde_json::from_str(event).map_err(|error| usage_error(error.to_string()))?;
    let deadline = std::time::Instant::now() + BINDING_RETRY_WINDOW;
    loop {
        if append_shell_event_within(database, event.clone(), BINDING_RETRY_TIMEOUT).is_ok()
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
    let client = crate::host::IpcClient::connect(paths.socket()).map_err(session_backend_error)?;
    let mut params = serde_json::Map::new();
    params.insert(
        "session".to_owned(),
        serde_json::Value::String(session.to_owned()),
    );
    params.insert("pid".to_owned(), serde_json::Value::from(pid));
    let reply = client
        .request("ansi.plugin.lease", params)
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
    println!(
        "typeset -gx ANSI_PLUGIN_SOCKET={} ANSI_PLUGIN_TOKEN={}\ntypeset -g _ANSI_LEASE={} _ANSI_PLUGIN_BIN={}\npath=(\"$_ANSI_PLUGIN_BIN\" $path)",
        shell_words::quote(socket),
        shell_words::quote(token),
        shell_words::quote(lease_id),
        shell_words::quote(bin),
    );
    Ok(0)
}

fn release_plugins(database: &str, lease_id: &str) -> Result<u8, CliError> {
    let paths = crate::host::runtime_services::RuntimePaths::for_database(database)?;
    if !super::serve::lease_is_held(&paths).unwrap_or(false) {
        return Ok(0);
    }
    if let Ok(client) = crate::host::IpcClient::connect(paths.socket()) {
        let mut params = serde_json::Map::new();
        params.insert(
            "lease_id".to_owned(),
            serde_json::Value::String(lease_id.to_owned()),
        );
        let _released = client.request("ansi.plugin.release", params);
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
    let exit_code = if status == "-" {
        None
    } else {
        Some(
            status
                .parse()
                .map_err(|error| usage_error(format!("invalid status: {error}")))?,
        )
    };
    let record = ShellCommandRecord {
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
    };
    append_shell_event(database, shell_command_event(session, &record))?;
    Ok(0)
}

/// Streams the agent's completed commands after `after` as NUL-separated
/// cursor, id, and source triples, ending with `done`.
fn export_history(database: &Path, session: &str, after: &str) -> Result<u8, CliError> {
    let after = after
        .parse()
        .map_err(|error| usage_error(format!("invalid cursor: {error}")))?;
    let mut output = io::stdout().lock();
    for record in shell_records(database, session, after)? {
        if record.actor != "agent" || !record.executed || record.completed_ms.is_none() {
            continue;
        }
        write!(
            output,
            "{}\0{}\0{}\0",
            record.cursor, record.id, record.command
        )?;
    }
    write!(output, "done\0\0\0")?;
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
    let dispatch = Dispatch::open(&database).map_err(session_backend_error)?;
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
        .ok_or_else(|| usage_error("pass --session or initialize this shell with ansi init zsh"))?;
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

fn append_shell_event(database: &Path, event: ansi_journal::Event) -> Result<(), CliError> {
    append_shell_event_within(database, event, BINDING_TIMEOUT)
}

fn append_shell_event_within(
    database: &Path,
    event: ansi_journal::Event,
    deadline: std::time::Duration,
) -> Result<(), CliError> {
    if let Some(parent) = database.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(socket) = served_socket(database)? {
        let backend = Backend::attach_with_timeout(&socket, database, deadline)
            .map_err(session_backend_error)?;
        backend.append(event).map_err(session_backend_error)?;
    } else {
        let mut dispatch = Dispatch::open(database).map_err(session_backend_error)?;
        crate::host::append_session_event(&mut dispatch, event).map_err(session_backend_error)?;
    }
    Ok(())
}
