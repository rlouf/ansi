//! Generic `ansi-invoke` command interpreter shared between the guest VM
//! (`ansi-shell`) and leased host shells (`ansi`).
//!
//! Having one interpreter compile into both sides of the VM boundary guarantees
//! identical schema-driven argument parsing, `--help` / `--ansi-describe`
//! rendering, atomic `--ansi-output` saving, and structured error handling
//! whether `/.actions` is kernel-mounted or reached over a userspace 9P socket.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ansi_action::cli::{
    CliMode, exit_code, parse_cli_args, parse_stub_action_id, render_describe, render_help,
};
use ansi_action::{ActionError, ActionErrorCode, ActionId, ActionReply, ActionRequest, ActionSpec};
use serde_json::Value;

use crate::Client;

/// Default timeout for host-socket replies during action invocation.
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);

/// How `ansi-invoke` reaches the session's 9P action and resource namespace.
#[derive(Clone, Debug)]
pub enum InvokeTransport {
    /// Mounted filesystem inside the guest VM (typically `/agent` or `/`).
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

/// Runs `ansi-invoke` with `argv` (excluding program name `argv[0]`), writing
/// stdout/stderr to the supplied streams and returning a process exit code.
pub fn run_invoke(
    transport: &InvokeTransport,
    argv: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let mut backend = match Backend::connect(transport) {
        Ok(backend) => backend,
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: {error}");
            return exit_code::REFUSED;
        }
    };
    run_with_backend(&mut backend, argv, stdin, stdout, stderr)
}

fn run_with_backend(
    backend: &mut Backend,
    argv: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some((first, rest)) = argv.split_first() else {
        let _ = writeln!(
            stderr,
            "usage: ansi-invoke <ACTION_PATH|ACTION_ID> [ARGS...]\n       \
             ansi-invoke list\n       \
             ansi-invoke status|wait|cancel <RECEIPT_PATH> [--ansi-output FILE] [--ansi-force]"
        );
        return exit_code::USAGE;
    };

    match first.as_str() {
        "list" => {
            if !rest.is_empty() {
                let _ = writeln!(stderr, "ansi-invoke: list takes no arguments");
                return exit_code::USAGE;
            }
            return match backend.list_actions() {
                Ok(ids) => {
                    for id in ids {
                        let _ = writeln!(stdout, "{}", id.tool_path());
                    }
                    exit_code::SUCCESS
                }
                Err(error) => {
                    let _ = writeln!(stderr, "ansi-invoke: {error}");
                    exit_code::REFUSED
                }
            };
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
        "wait" => return run_wait(backend, rest, stdout, stderr),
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
            let _ = writeln!(stderr, "ansi-invoke: {}: {error}", action_id.tool_path());
            return exit_code::REFUSED;
        }
    };

    let parsed = match parse_cli_args(&spec, rest) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = writeln!(stderr, "{}: {error}", action_id.tool_path());
            return exit_code::USAGE;
        }
    };

    match parsed.mode {
        CliMode::Help => {
            let _ = write!(stdout, "{}", render_help(&spec, &action_id.tool_path()));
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

    let input = match &parsed.input_source {
        Some(source) => match read_json_input(source, stdin) {
            Ok(value) => value,
            Err(error) => {
                let _ = writeln!(stderr, "{}: {error}", action_id.tool_path());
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

    let reply = match backend.invoke_action(&action_id, &request) {
        Ok(reply) => reply,
        Err(error) => {
            let _ = writeln!(stderr, "{}: {error}", action_id.tool_path());
            let _ = writeln!(
                stderr,
                "ansi-invoke: request key: {key}; retry with --ansi-key {key} to recover"
            );
            return exit_code::REFUSED;
        }
    };

    match reply {
        ActionReply::Sync { result, .. } => deliver_json(
            &result,
            parsed.output.as_deref(),
            parsed.force,
            stdout,
            stderr,
        ),
        ActionReply::Async { resource_path, .. } => {
            if parsed.no_wait {
                let _ = writeln!(stdout, "{resource_path}");
                return exit_code::SUCCESS;
            }
            wait_for_receipt(
                backend,
                &resource_path,
                Some(&key),
                parsed.output.as_deref(),
                parsed.force,
                stdout,
                stderr,
            )
        }
        ActionReply::Refused { error, .. } => {
            print_refusal(&action_id.tool_path(), &error, stderr);
            error_exit_code(error.code)
        }
    }
}

fn run_wait(
    backend: &mut Backend,
    args: &[String],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let mut receipt: Option<String> = None;
    let mut output: Option<PathBuf> = None;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--ansi-output" | "-o" => {
                if i + 1 >= args.len() {
                    let _ = writeln!(stderr, "ansi-invoke: --ansi-output requires a file path");
                    return exit_code::USAGE;
                }
                i += 1;
                output = Some(PathBuf::from(&args[i]));
            }
            "--ansi-force" | "--force" => {
                force = true;
            }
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
        let _ = writeln!(stderr, "ansi-invoke: --ansi-force requires --ansi-output");
        return exit_code::USAGE;
    }
    wait_for_receipt(
        backend,
        &receipt,
        None,
        output.as_deref(),
        force,
        stdout,
        stderr,
    )
}

fn wait_for_receipt(
    backend: &mut Backend,
    receipt: &str,
    key: Option<&str>,
    output: Option<&Path>,
    force: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let base = receipt.trim_end_matches('/');
    let result_bytes = match backend.read_path(&format!("{base}/result")) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: {receipt}: {error}");
            if let Some(k) = key {
                let _ = writeln!(stderr, "ansi-invoke: request key: {k}");
            }
            let _ = writeln!(
                stderr,
                "ansi-invoke: invocation: {receipt}; retry `ansi-invoke wait {receipt}` to recover"
            );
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
            return exit_code::FAILED;
        }
    };
    let state = serde_json::from_slice::<Value>(&status_bytes)
        .ok()
        .and_then(|doc| doc.get("state").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());

    match state.as_str() {
        "succeeded" => deliver_bytes(&result_bytes, output, force, stdout, stderr),
        "cancelled" => {
            let _ = stderr.write_all(&result_bytes);
            let _ = writeln!(stderr, "ansi-invoke: invocation {receipt} was cancelled");
            exit_code::CANCELLED
        }
        _failed_or_unknown => {
            let _ = stderr.write_all(&result_bytes);
            if let Some(k) = key {
                let _ = writeln!(stderr, "ansi-invoke: request key: {k}");
            }
            let _ = writeln!(
                stderr,
                "ansi-invoke: invocation {receipt} ended in state {state}"
            );
            exit_code::FAILED
        }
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

fn deliver_json(
    value: &Value,
    output: Option<&Path>,
    force: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let mut bytes = match serde_json::to_vec(value) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(stderr, "ansi-invoke: cannot encode result: {error}");
            return exit_code::FAILED;
        }
    };
    bytes.push(b'\n');
    deliver_bytes(&bytes, output, force, stdout, stderr)
}

fn deliver_bytes(
    bytes: &[u8],
    output: Option<&Path>,
    force: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(destination) = output else {
        if let Err(error) = stdout.write_all(bytes).and_then(|()| stdout.flush()) {
            let _ = writeln!(stderr, "ansi-invoke: stdout write failed: {error}");
            return exit_code::REFUSED;
        }
        return exit_code::SUCCESS;
    };
    match publish_atomic(destination, bytes, force) {
        Ok(()) => exit_code::SUCCESS,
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
        fs::hard_link(&temp, destination).and_then(|()| fs::remove_file(&temp))
    };
    if let Err(error) = publish_res {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn print_refusal(command: &str, error: &ActionError, stderr: &mut dyn Write) {
    let _ = writeln!(stderr, "{command}: {}", error.message);
}

const fn error_exit_code(code: ActionErrorCode) -> u8 {
    match code {
        ActionErrorCode::ValidationFailed | ActionErrorCode::InvalidKey => exit_code::USAGE,
        ActionErrorCode::Denied
        | ActionErrorCode::KeyConflict
        | ActionErrorCode::NotFound
        | ActionErrorCode::PreconditionFailed => exit_code::REFUSED,
        ActionErrorCode::Cancelled => exit_code::CANCELLED,
        ActionErrorCode::ExecutionFailed
        | ActionErrorCode::OutcomeUnknown
        | ActionErrorCode::Internal => exit_code::FAILED,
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
                let client = Client::connect(socket, actor)?;
                client.set_reply_timeout(Some(REPLY_TIMEOUT))?;
                Ok(Self::Ninep(client))
            }
        }
    }

    fn resolve_mounted(&self, path: &str) -> PathBuf {
        let Self::Mounted { root } = self else {
            unreachable!()
        };
        let rel = path.trim_start_matches('/');
        root.join(rel)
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
                let file = self.resolve_mounted(&format!("{protocol_path}/action.json"));
                let bytes = fs::read(file)?;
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
