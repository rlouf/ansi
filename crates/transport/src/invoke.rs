//! Generic `ansi-invoke` command interpreter shared between the guest VM
//! (`ansi-shell`) and leased host shells (`ansi`).
//!
//! Having one interpreter compile into both sides of the VM boundary guarantees
//! identical schema-driven argument parsing, `--help` / `--ansi-describe`
//! rendering, atomic `--ansi-output` saving, signal recovery diagnostics, and
//! structured error handling whether `/.actions` is kernel-mounted or reached
//! over a userspace 9P socket.

use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal as _, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;

use crate::Client;
use crate::action::cli::{
    CliMode, exit_code, parse_cli_args, parse_stub_action_id, render_describe, render_help,
    render_usage,
};
use crate::action::{
    ActionError, ActionErrorCode, ActionId, ActionReply, ActionRequest, ActionSpec,
};

/// Default timeout for host-socket replies during action invocation.
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);

/// How `ansi-invoke` reaches the session's 9P action namespace.
#[derive(Clone, Debug)]
pub enum InvokeTransport {
    /// Mounted filesystem inside the guest VM (typically `/agent`).
    Mounted {
        /// Mount root directory containing `.actions/`.
        root: PathBuf,
    },
    /// Userspace 9P connection over a Unix socket (leased host shell or tests).
    NinepSocket {
        /// Private 9P socket path.
        socket: PathBuf,
        /// Actor binding or plugin lease token.
        actor: String,
    },
}

#[derive(Default)]
struct InterruptState {
    key: Option<String>,
    invocation: Option<String>,
    is_wait: bool,
}

impl InterruptState {
    fn write_diagnostics(&self, stderr: &mut dyn Write) {
        if self.is_wait
            && let Some(inv) = &self.invocation
        {
            let _ = writeln!(
                stderr,
                "ansi-invoke: invocation: {inv}; retry `ansi-invoke wait {inv}` to recover"
            );
        }
        if let Some(key) = &self.key {
            let _ = writeln!(stderr, "ansi-invoke: request key: {key}");
            if let Some(inv) = &self.invocation {
                let _ = writeln!(stderr, "ansi-invoke: invocation: {inv}");
            }
            let _ = writeln!(
                stderr,
                "ansi-invoke: recover with the same command, --key, and input; local interruption does not cancel remote work"
            );
        }
    }
}

fn spawn_signal_guard() -> Arc<Mutex<InterruptState>> {
    let state = Arc::new(Mutex::new(InterruptState::default()));
    let watcher = Arc::clone(&state);
    if let Ok(mut signals) = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ]) {
        let _ = std::thread::Builder::new()
            .name("ansi-invoke-sig".into())
            .spawn(move || {
                if signals.forever().next().is_some() {
                    let guard = watcher.lock().unwrap_or_else(PoisonError::into_inner);
                    let mut stderr = io::stderr().lock();
                    let _ = writeln!(stderr, "ansi-invoke: interrupted; stopped the local wait");
                    guard.write_diagnostics(&mut stderr);
                    let _ = stderr.flush();
                    std::process::exit(i32::from(exit_code::CANCELLED));
                }
            });
    }
    state
}

fn set_interrupt_state(
    interrupt: Option<&Arc<Mutex<InterruptState>>>,
    key: Option<String>,
    invocation: Option<String>,
    is_wait: bool,
) {
    if let Some(state) = interrupt {
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.key = key;
        guard.invocation = invocation;
        guard.is_wait = is_wait;
    }
}

/// Runs `ansi-invoke` in a standalone process with SIGINT/SIGTERM/SIGHUP recovery
/// diagnostics, returning the process exit code.
#[must_use]
pub fn run_invoke_process(transport: &InvokeTransport, argv: &[String]) -> u8 {
    let interrupt = spawn_signal_guard();
    // The signal handler thread must be able to report the request key and
    // exit while the main thread is blocked waiting for a result.
    let stdout_is_tty = io::stdout().is_terminal();
    let stderr_is_tty = io::stderr().is_terminal();
    run_invoke_inner(
        transport,
        argv,
        &mut io::stdin().lock(),
        &mut io::stdout(),
        &mut io::stderr(),
        stdout_is_tty,
        stderr_is_tty,
        Some(&interrupt),
    )
}

/// Runs `ansi-invoke` with `argv` (excluding program name `argv[0]`), writing
/// stdout/stderr to the supplied streams and returning a process exit code.
pub fn run_invoke(
    transport: &InvokeTransport,
    argv: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    run_invoke_inner(transport, argv, stdin, stdout, stderr, false, false, None)
}

#[allow(clippy::too_many_arguments)]
fn run_invoke_inner(
    transport: &InvokeTransport,
    argv: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stdout_is_tty: bool,
    stderr_is_tty: bool,
    interrupt: Option<&Arc<Mutex<InterruptState>>>,
) -> u8 {
    let Some((first, rest)) = argv.split_first() else {
        let _ = writeln!(
            stderr,
            "usage: ansi-invoke <COMMAND_PATH|ACTION_ID> [ARGS...]\n       \
             ansi-invoke list\n       \
             ansi-invoke status|wait|cancel <RECEIPT_PATH> [-o|--output FILE] [--force]"
        );
        return exit_code::USAGE;
    };

    let mut backend = match Backend::connect(transport) {
        Ok(backend) => backend,
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: {error}");
            return exit_code::REFUSED;
        }
    };

    match first.as_str() {
        "list" => {
            if !rest.is_empty() {
                let _ = writeln!(stderr, "ansi-invoke: list takes no arguments");
                return exit_code::USAGE;
            }
            return list_commands(&mut backend, stdout, stderr);
        }
        "status" => {
            let [receipt] = rest else {
                let _ = writeln!(stderr, "usage: ansi-invoke status <RECEIPT_PATH>");
                return exit_code::USAGE;
            };
            return match backend.read_path(&format!("{}/status", receipt.trim_end_matches('/'))) {
                Ok(bytes) => {
                    let _ = stdout.write_all(&bytes);
                    exit_code::SUCCESS
                }
                Err(error) => {
                    let _ = writeln!(stderr, "ansi-invoke: {receipt}: {error}");
                    exit_code::REFUSED
                }
            };
        }
        "cancel" => {
            let [receipt] = rest else {
                let _ = writeln!(stderr, "usage: ansi-invoke cancel <RECEIPT_PATH>");
                return exit_code::USAGE;
            };
            return match backend.write_ctl(
                &format!("{}/ctl", receipt.trim_end_matches('/')),
                b"cancel\n",
            ) {
                Ok(_) => exit_code::SUCCESS,
                Err(error) => {
                    let _ = writeln!(stderr, "ansi-invoke: {receipt}: {error}");
                    exit_code::REFUSED
                }
            };
        }
        "wait" => {
            return run_wait(
                &mut backend,
                rest,
                stdout_is_tty,
                stderr_is_tty,
                stdout,
                stderr,
                interrupt,
            );
        }
        _ => {}
    }

    let action_id = match resolve_action_id(first) {
        Ok(id) => id,
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: {error}");
            return exit_code::USAGE;
        }
    };

    let spec = match backend.describe_action(&action_id) {
        Ok(spec) => spec,
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: {first}: {error}");
            return exit_code::REFUSED;
        }
    };
    let command_path = spec.command_path();

    let parsed = match parse_cli_args(&spec, rest) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = writeln!(stderr, "{command_path}: {error}");
            let _ = writeln!(stderr, "{}", render_usage(&spec, &command_path));
            let _ = writeln!(stderr, "Run `{command_path} --help` for full usage.");
            return exit_code::USAGE;
        }
    };

    match parsed.mode {
        CliMode::Help => {
            let _ = write!(stdout, "{}", render_help(&spec, &command_path));
            return exit_code::SUCCESS;
        }
        CliMode::Describe => match render_describe(&spec) {
            Ok(rendered) => {
                let _ = write!(stdout, "{rendered}");
                return exit_code::SUCCESS;
            }
            Err(error) => {
                let _ = writeln!(stderr, "ansi-invoke: {error}");
                return exit_code::FAILED;
            }
        },
        CliMode::Execute => {}
    }

    if let Some(dest) = parsed.output.as_deref()
        && let Err(error) = precheck_output(dest, parsed.force)
    {
        let _ = writeln!(stderr, "ansi-invoke: {}: {error}", dest.display());
        return exit_code::REFUSED;
    }

    let input = match &parsed.input_source {
        Some(source) => match read_json_input(source, stdin) {
            Ok(value) => value,
            Err(error) => {
                let _ = writeln!(stderr, "{command_path}: {error}");
                return exit_code::USAGE;
            }
        },
        None => parsed.arguments,
    };

    let key = parsed
        .key
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let request = ActionRequest {
        key: Some(key.clone()),
        input,
    };
    set_interrupt_state(interrupt, Some(key.clone()), None, false);

    let reply = match backend.invoke_action(&action_id, &request) {
        Ok(reply) => reply,
        Err(error) => {
            let _ = writeln!(stderr, "{command_path}: {error}");
            let _ = writeln!(stderr, "ansi-invoke: request key: {key}");
            return exit_code::REFUSED;
        }
    };

    match reply {
        ActionReply::Sync { result, .. } => {
            set_interrupt_state(interrupt, None, None, false);
            deliver_json(
                &result,
                parsed.output.as_deref(),
                parsed.force,
                stdout_is_tty,
                stderr_is_tty,
                stdout,
                stderr,
            )
        }
        ActionReply::Async { resource_path, .. } => {
            set_interrupt_state(
                interrupt,
                Some(key.clone()),
                Some(resource_path.clone()),
                false,
            );
            if parsed.no_wait {
                if let Err(error) = writeln!(stdout, "{resource_path}") {
                    let _ = writeln!(stderr, "ansi-invoke: {error}");
                    let _ = writeln!(stderr, "ansi-invoke: request key: {key}");
                    let _ = writeln!(stderr, "ansi-invoke: invocation: {resource_path}");
                    return exit_code::REFUSED;
                }
                return exit_code::SUCCESS;
            }
            wait_for_receipt(
                &mut backend,
                &resource_path,
                Some(&key),
                parsed.output.as_deref(),
                parsed.force,
                stdout_is_tty,
                stderr_is_tty,
                false,
                stdout,
                stderr,
            )
        }
        ActionReply::Refused { error, .. } => {
            set_interrupt_state(interrupt, None, None, false);
            print_refusal(&command_path, &error, stderr);
            error_exit_code(error.code)
        }
    }
}

fn list_commands(backend: &mut Backend, stdout: &mut dyn Write, stderr: &mut dyn Write) -> u8 {
    match backend.list_actions() {
        Ok(ids) => {
            let mut paths = Vec::with_capacity(ids.len());
            for id in ids {
                let path = backend
                    .describe_action(&id)
                    .map_or_else(|_| id.tool_path(), |spec| spec.command_path());
                paths.push(path);
            }
            paths.sort();
            for path in paths {
                let _ = writeln!(stdout, "{path}");
            }
            exit_code::SUCCESS
        }
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: {error}");
            exit_code::REFUSED
        }
    }
}

fn run_wait(
    backend: &mut Backend,
    args: &[String],
    stdout_is_tty: bool,
    stderr_is_tty: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    interrupt: Option<&Arc<Mutex<InterruptState>>>,
) -> u8 {
    let mut receipt: Option<String> = None;
    let mut output: Option<PathBuf> = None;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--output" | "--ansi-output" | "-o" => {
                let Some(val) = args.get(i + 1) else {
                    let _ = writeln!(stderr, "ansi-invoke: --output requires a file path");
                    return exit_code::USAGE;
                };
                output = Some(PathBuf::from(val));
                i += 2;
                continue;
            }
            other if other.starts_with("--output=") || other.starts_with("--ansi-output=") => {
                let val = other.split_once('=').map_or("", |(_, v)| v);
                if val.is_empty() {
                    let _ = writeln!(stderr, "ansi-invoke: --output requires a file path");
                    return exit_code::USAGE;
                }
                output = Some(PathBuf::from(val));
            }
            "--force" | "--ansi-force" => force = true,
            other if other.starts_with('-') => {
                let _ = writeln!(stderr, "ansi-invoke: unknown wait option {other}");
                return exit_code::USAGE;
            }
            other => {
                if receipt.is_some() {
                    let _ = writeln!(stderr, "ansi-invoke: unexpected extra argument {other}");
                    return exit_code::USAGE;
                }
                receipt = Some(other.to_owned());
            }
        }
        i += 1;
    }
    let Some(receipt) = receipt else {
        let _ = writeln!(stderr, "usage: ansi-invoke wait <RECEIPT_PATH>");
        return exit_code::USAGE;
    };
    if force && output.is_none() {
        let _ = writeln!(stderr, "ansi-invoke: --force requires --output");
        return exit_code::USAGE;
    }
    if let Some(dest) = output.as_deref()
        && let Err(error) = precheck_output(dest, force)
    {
        let _ = writeln!(stderr, "ansi-invoke: {}: {error}", dest.display());
        return exit_code::REFUSED;
    }
    set_interrupt_state(interrupt, None, Some(receipt.clone()), true);
    wait_for_receipt(
        backend,
        &receipt,
        None,
        output.as_deref(),
        force,
        stdout_is_tty,
        stderr_is_tty,
        true,
        stdout,
        stderr,
    )
}

#[allow(clippy::too_many_arguments)]
fn wait_for_receipt(
    backend: &mut Backend,
    receipt: &str,
    key: Option<&str>,
    output: Option<&Path>,
    force: bool,
    stdout_is_tty: bool,
    stderr_is_tty: bool,
    is_wait: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let base = receipt.trim_end_matches('/');
    let write_recovery = |stderr: &mut dyn Write| {
        if is_wait {
            let _ = writeln!(
                stderr,
                "ansi-invoke: invocation: {receipt}; retry `ansi-invoke wait {receipt}` to recover"
            );
        }
        if let Some(k) = key {
            let _ = writeln!(stderr, "ansi-invoke: request key: {k}");
            let _ = writeln!(stderr, "ansi-invoke: invocation: {receipt}");
        }
    };

    let result_bytes = match backend.read_path(&format!("{base}/result")) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: {receipt}: {error}");
            write_recovery(stderr);
            return exit_code::REFUSED;
        }
    };
    let status_bytes = match backend.read_path(&format!("{base}/status")) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(
                stderr,
                "ansi-invoke: {receipt}: cannot read status: {error}"
            );
            write_recovery(stderr);
            return exit_code::FAILED;
        }
    };
    let state = serde_json::from_slice::<Value>(&status_bytes)
        .ok()
        .and_then(|doc| doc.get("state").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());

    match state.as_str() {
        "succeeded" => {
            let code = deliver_bytes(
                &result_bytes,
                output,
                force,
                stdout_is_tty,
                stderr_is_tty,
                stdout,
                stderr,
            );
            if code != exit_code::SUCCESS {
                write_recovery(stderr);
            }
            code
        }
        "cancelled" => {
            write_stderr_payload(&result_bytes, stderr);
            let _ = writeln!(stderr, "ansi-invoke: invocation {receipt} was cancelled");
            write_recovery(stderr);
            exit_code::CANCELLED
        }
        _failed_or_unknown => {
            write_stderr_payload(&result_bytes, stderr);
            let _ = writeln!(
                stderr,
                "ansi-invoke: invocation {receipt} ended in state {state}"
            );
            write_recovery(stderr);
            exit_code::FAILED
        }
    }
}

fn write_stderr_payload(bytes: &[u8], stderr: &mut dyn Write) {
    if bytes.is_empty() {
        return;
    }
    let _ = stderr.write_all(bytes);
    if !bytes.ends_with(b"\n") {
        let _ = stderr.write_all(b"\n");
    }
}

fn resolve_action_id(target: &str) -> Result<ActionId, String> {
    if let Ok(bytes) = fs::read(target)
        && let Some(id) = parse_stub_action_id(&bytes)
    {
        return Ok(id);
    }
    if target.contains('/') {
        return ActionId::from_path(target).map_err(|e| e.to_string());
    }
    target.parse::<ActionId>().map_err(|e| e.to_string())
}

fn read_json_input(source: &str, stdin: &mut dyn Read) -> io::Result<Value> {
    let mut raw = Vec::new();
    if source == "-" {
        stdin.read_to_end(&mut raw)?;
    } else {
        raw = fs::read(source)?;
    }
    serde_json::from_slice(&raw).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid JSON input: {error}"),
        )
    })
}

fn precheck_output(destination: &Path, force: bool) -> io::Result<()> {
    if !force && fs::symlink_metadata(destination).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "already exists; use --force to replace it",
        ));
    }
    if fs::metadata(destination).is_ok_and(|meta| meta.is_dir()) {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "output destination is a directory",
        ));
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let meta = fs::metadata(parent)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "output parent is not a directory",
        ));
    }
    Ok(())
}

fn deliver_json(
    value: &Value,
    output: Option<&Path>,
    force: bool,
    stdout_is_tty: bool,
    stderr_is_tty: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let encoded = if output.is_none() && stdout_is_tty {
        serde_json::to_vec_pretty(value)
    } else {
        serde_json::to_vec(value)
    };
    let mut bytes = match encoded {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: cannot encode result: {error}");
            return exit_code::FAILED;
        }
    };
    bytes.push(b'\n');
    deliver_bytes(&bytes, output, force, false, stderr_is_tty, stdout, stderr)
}

fn deliver_bytes(
    bytes: &[u8],
    output: Option<&Path>,
    force: bool,
    stdout_is_tty: bool,
    stderr_is_tty: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(destination) = output else {
        let formatted;
        let to_write = if stdout_is_tty
            && let Ok(value) = serde_json::from_slice::<Value>(bytes)
            && let Ok(mut pretty) = serde_json::to_vec_pretty(&value)
        {
            pretty.push(b'\n');
            formatted = pretty;
            formatted.as_slice()
        } else {
            bytes
        };
        if let Err(error) = stdout.write_all(to_write).and_then(|()| stdout.flush()) {
            let _ = writeln!(stderr, "ansi-invoke: stdout write failed: {error}");
            return exit_code::REFUSED;
        }
        return exit_code::SUCCESS;
    };
    match publish_atomic(destination, bytes, force) {
        Ok(()) => {
            if stderr_is_tty {
                let _ = writeln!(stderr, "Saved result to {}", destination.display());
            }
            exit_code::SUCCESS
        }
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: {}: {error}", destination.display());
            exit_code::REFUSED
        }
    }
}

fn publish_atomic(destination: &Path, bytes: &[u8], force: bool) -> io::Result<()> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(".ansi-invoke.{}", uuid::Uuid::new_v4()));
    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    let publish_res = if force {
        fs::rename(&temp, destination)
    } else {
        fs::hard_link(&temp, destination)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "already exists; use --force to replace it",
                    )
                } else {
                    error
                }
            })
            .and_then(|()| fs::remove_file(&temp))
    };
    if let Err(error) = publish_res {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn print_refusal(command: &str, error: &ActionError, stderr: &mut dyn Write) {
    let _ = writeln!(stderr, "{command}: {}", error.message);
    if error.code == ActionErrorCode::ValidationFailed {
        let _ = writeln!(stderr, "Run `{command} --help` for full usage.");
    }
}

const fn error_exit_code(code: ActionErrorCode) -> u8 {
    match code {
        ActionErrorCode::ValidationFailed | ActionErrorCode::InvalidKey => exit_code::USAGE,
        ActionErrorCode::Refused | ActionErrorCode::KeyConflict | ActionErrorCode::NotFound => {
            exit_code::REFUSED
        }
        ActionErrorCode::Cancelled => exit_code::CANCELLED,
        ActionErrorCode::ExecutionFailed | ActionErrorCode::Internal => exit_code::FAILED,
    }
}

enum Backend {
    Mounted { root: PathBuf },
    Ninep(Client),
}

impl Backend {
    fn connect(transport: &InvokeTransport) -> io::Result<Self> {
        match transport {
            InvokeTransport::Mounted { root } => Ok(Self::Mounted { root: root.clone() }),
            InvokeTransport::NinepSocket { socket, actor } => {
                let client = Client::connect(socket, actor).map_err(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "this shell holds no plugin lease",
                        )
                    } else {
                        io::Error::new(
                            error.kind(),
                            format!("cannot reach the tool namespace: {error}"),
                        )
                    }
                })?;
                client.set_reply_timeout(Some(REPLY_TIMEOUT))?;
                Ok(Self::Ninep(client))
            }
        }
    }

    fn resolve_mounted(&self, path: &str) -> PathBuf {
        let Self::Mounted { root } = self else {
            unreachable!()
        };
        if let Some(rest) = path.strip_prefix("/agent/")
            && root == Path::new("/agent")
        {
            return root.join(rest);
        }
        root.join(path.trim_start_matches('/'))
    }

    fn list_actions(&mut self) -> io::Result<Vec<ActionId>> {
        match self {
            Self::Ninep(client) => client.list_actions(),
            Self::Mounted { root } => {
                let actions_dir = root.join(".actions");
                let mut ids = Vec::new();
                let Ok(groups) = fs::read_dir(&actions_dir) else {
                    return Ok(ids);
                };
                for group_entry in groups.flatten() {
                    let group = group_entry.file_name().to_string_lossy().into_owned();
                    if group == "help" || !group_entry.path().is_dir() {
                        continue;
                    }
                    let Ok(tools) = fs::read_dir(group_entry.path()) else {
                        continue;
                    };
                    for tool_entry in tools.flatten() {
                        let name = tool_entry.file_name().to_string_lossy().into_owned();
                        if name == "help" {
                            continue;
                        }
                        if let Ok(id) = ActionId::new(&group, &name) {
                            ids.push(id);
                        }
                    }
                }
                ids.sort();
                Ok(ids)
            }
        }
    }

    fn describe_action(&mut self, id: &ActionId) -> io::Result<ActionSpec> {
        let protocol_path = id.protocol_path();
        match self {
            Self::Ninep(client) => client.describe_action(&protocol_path),
            Self::Mounted { .. } => {
                let bytes =
                    fs::read(self.resolve_mounted(&format!("{protocol_path}/action.json")))?;
                serde_json::from_slice(&bytes).map_err(io::Error::other)
            }
        }
    }

    fn invoke_action(&mut self, id: &ActionId, req: &ActionRequest) -> io::Result<ActionReply> {
        let protocol_path = id.protocol_path();
        match self {
            Self::Ninep(client) => client.invoke_action(&protocol_path, req),
            Self::Mounted { .. } => {
                let file_path = self.resolve_mounted(&format!("{protocol_path}/call"));
                let mut frame = serde_json::to_vec(req).map_err(io::Error::other)?;
                frame.push(b'\n');
                let mut handle = OpenOptions::new().read(true).write(true).open(file_path)?;
                handle.write_all(&frame)?;
                handle.flush()?;
                let mut reply = Vec::new();
                handle.read_to_end(&mut reply)?;
                serde_json::from_slice(&reply).map_err(io::Error::other)
            }
        }
    }

    fn read_path(&mut self, path: &str) -> io::Result<Vec<u8>> {
        match self {
            Self::Ninep(client) => client.read(path),
            Self::Mounted { .. } => fs::read(self.resolve_mounted(path)),
        }
    }

    fn write_ctl(&mut self, path: &str, line: &[u8]) -> io::Result<Vec<u8>> {
        match self {
            Self::Ninep(client) => client.call(path, line),
            Self::Mounted { .. } => {
                let mut handle = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(self.resolve_mounted(path))?;
                handle.write_all(line)?;
                handle.flush()?;
                let mut reply = Vec::new();
                handle.read_to_end(&mut reply)?;
                Ok(reply)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn delivers_pretty_json_on_tty_and_compact_when_piped() {
        let value = json!({"a": 1, "b": true});
        let mut piped = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            deliver_json(&value, None, false, false, false, &mut piped, &mut err),
            exit_code::SUCCESS
        );
        assert_eq!(String::from_utf8(piped).unwrap(), "{\"a\":1,\"b\":true}\n");

        let mut tty = Vec::new();
        assert_eq!(
            deliver_json(&value, None, false, true, false, &mut tty, &mut err),
            exit_code::SUCCESS
        );
        let tty_text = String::from_utf8(tty).unwrap();
        assert!(tty_text.contains("\n  \"a\": 1"), "{tty_text}");
    }

    #[test]
    fn stderr_payload_helper_always_terminates_with_newline() {
        let mut buf = Vec::new();
        write_stderr_payload(br#"{"error":"boom"}"#, &mut buf);
        assert_eq!(buf, b"{\"error\":\"boom\"}\n");

        let mut buf_nl = Vec::new();
        write_stderr_payload(b"{\"error\":\"boom\"}\n", &mut buf_nl);
        assert_eq!(buf_nl, b"{\"error\":\"boom\"}\n");
    }
}
