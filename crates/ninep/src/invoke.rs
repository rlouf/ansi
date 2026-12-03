//! Generic `ansi-invoke` and `call` command interpreter shared between the
//! guest VM (`ansi-shell`) and leased host shells (`ansi`).
//!
//! Having one interpreter compile into both sides of the VM boundary guarantees
//! identical schema-driven argument parsing, `--help` / `--ansi-describe`
//! rendering, `call` compatibility, atomic output saving, signal recovery
//! diagnostics, and structured error handling whether `/.actions` is
//! kernel-mounted or reached over a userspace 9P socket.

use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal as _, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;

use crate::Client;
use crate::action::cli::{
    CliMode, exit_code, parse_cli_args, parse_stub_action_id, render_describe, render_help,
};
use crate::action::{
    ActionError, ActionErrorCode, ActionId, ActionReply, ActionRequest, ActionSpec,
};

/// Default timeout for host-socket replies during action invocation.
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);
/// Maximum raw or framed JSON input size accepted by `call`.
const MAX_CALL_JSON_BYTES: usize = 65_536;

/// How `ansi-invoke` / `call` reaches the session's 9P action namespace.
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

/// Recovery metadata printed to stderr if a CLI process is interrupted by a signal.
#[derive(Default)]
struct InterruptState {
    prefix: &'static str,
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
                "{}: invocation: {inv}; retry {} wait with this path to recover",
                self.prefix, self.prefix
            );
        }
        if let Some(key) = &self.key {
            let _ = writeln!(stderr, "{}: request key: {key}", self.prefix);
            if let Some(inv) = &self.invocation {
                let _ = writeln!(stderr, "{}: invocation: {inv}", self.prefix);
            }
            let _ = writeln!(
                stderr,
                "{}: recover with the same service, key, and input; local interruption does not cancel remote work",
                self.prefix
            );
        }
    }
}

fn spawn_signal_guard(prefix: &'static str) -> Arc<Mutex<InterruptState>> {
    let state = Arc::new(Mutex::new(InterruptState {
        prefix,
        ..Default::default()
    }));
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
                    let _ = writeln!(
                        stderr,
                        "{}: interrupted; stopped the local wait",
                        guard.prefix
                    );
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
    if let Some(rest) = argv.first().filter(|a| a.as_str() == "--call") {
        let _ = rest;
        return run_call_process(transport, &argv[1..]);
    }
    let interrupt = spawn_signal_guard("ansi-invoke");
    let stderr_is_tty = io::stderr().is_terminal();
    run_invoke_inner(
        transport,
        argv,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
        stderr_is_tty,
        Some(&interrupt),
    )
}

/// Runs `call` in a standalone process with SIGINT/SIGTERM/SIGHUP recovery
/// diagnostics, returning the process exit code.
#[must_use]
pub fn run_call_process(transport: &InvokeTransport, argv: &[String]) -> u8 {
    let interrupt = spawn_signal_guard("call");
    let stdin_is_tty = io::stdin().is_terminal();
    let stderr_is_tty = io::stderr().is_terminal();
    run_call_inner(
        transport,
        argv,
        &mut io::stdin().lock(),
        stdin_is_tty,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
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
    if argv.first().map(String::as_str) == Some("--call") {
        return run_call(transport, &argv[1..], stdin, false, stdout, stderr, false);
    }
    run_invoke_inner(transport, argv, stdin, stdout, stderr, false, None)
}

/// Runs the `call` JSON tool helper interface over `transport`.
#[allow(clippy::too_many_arguments)]
pub fn run_call(
    transport: &InvokeTransport,
    argv: &[String],
    stdin: &mut dyn Read,
    stdin_is_tty: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stderr_is_tty: bool,
) -> u8 {
    run_call_inner(
        transport,
        argv,
        stdin,
        stdin_is_tty,
        stdout,
        stderr,
        stderr_is_tty,
        None,
    )
}

fn run_invoke_inner(
    transport: &InvokeTransport,
    argv: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stderr_is_tty: bool,
    interrupt: Option<&Arc<Mutex<InterruptState>>>,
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
            return list_tools(&mut backend, "ansi-invoke", stdout, stderr);
        }
        "status" => {
            let [receipt] = rest else {
                let _ = writeln!(stderr, "usage: ansi-invoke status <RECEIPT_PATH>");
                return exit_code::USAGE;
            };
            return read_status(&mut backend, "ansi-invoke", receipt, stdout, stderr);
        }
        "cancel" => {
            let [receipt] = rest else {
                let _ = writeln!(stderr, "usage: ansi-invoke cancel <RECEIPT_PATH>");
                return exit_code::USAGE;
            };
            return cancel_invocation(&mut backend, "ansi-invoke", receipt, stderr);
        }
        "wait" => {
            return run_invoke_wait(&mut backend, rest, stderr_is_tty, stdout, stderr, interrupt);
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
                let _ = writeln!(stderr, "{}: {error}", action_id.tool_path());
                return exit_code::USAGE;
            }
        },
        None => parsed.arguments,
    };

    let key = parsed
        .key
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    submit_and_maybe_wait(
        &mut backend,
        "ansi-invoke",
        &action_id,
        &key,
        input,
        parsed.no_wait,
        parsed.output.as_deref(),
        parsed.force,
        stderr_is_tty,
        stdout,
        stderr,
        interrupt,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_call_inner(
    transport: &InvokeTransport,
    argv: &[String],
    stdin: &mut dyn Read,
    stdin_is_tty: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stderr_is_tty: bool,
    interrupt: Option<&Arc<Mutex<InterruptState>>>,
) -> u8 {
    let mut output: Option<PathBuf> = None;
    let mut key: Option<String> = None;
    let mut force = false;
    let mut no_wait = false;
    let mut discovery: Option<&str> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut options = true;
    let mut i = 0;

    while i < argv.len() {
        let token = argv[i].as_str();
        if options {
            match token {
                "-o" | "--output" | "--key" => {
                    let Some(val) = argv.get(i + 1) else {
                        print_call_usage(stderr);
                        return exit_code::USAGE;
                    };
                    if val.is_empty() {
                        let _ = writeln!(stderr, "call: {token} requires a nonempty value");
                        return exit_code::USAGE;
                    }
                    if token == "--key" {
                        key = Some(val.clone());
                    } else {
                        output = Some(PathBuf::from(val));
                    }
                    i += 2;
                    continue;
                }
                "--" => {
                    options = false;
                    i += 1;
                    continue;
                }
                "--help" | "-h" => {
                    discovery = Some("help");
                    i += 1;
                    continue;
                }
                "--schema" => {
                    discovery = Some("schema");
                    i += 1;
                    continue;
                }
                "--list" => {
                    discovery = Some("list");
                    i += 1;
                    continue;
                }
                "--force" => {
                    force = true;
                    i += 1;
                    continue;
                }
                "--no-wait" => {
                    no_wait = true;
                    i += 1;
                    continue;
                }
                other if other.starts_with('-') => {
                    print_call_usage(stderr);
                    let _ = writeln!(stderr, "call: unknown option: {other}");
                    return exit_code::USAGE;
                }
                _ => {}
            }
        }
        positional.push(token);
        i += 1;
    }

    if discovery == Some("list") {
        if !positional.is_empty() || output.is_some() || key.is_some() || no_wait || force {
            let _ = writeln!(stderr, "call: list does not accept execution options");
            return exit_code::USAGE;
        }
        let mut backend = match Backend::connect(transport) {
            Ok(backend) => backend,
            Err(error) => {
                let _ = writeln!(stderr, "call: {error}");
                return exit_code::REFUSED;
            }
        };
        return list_tools(&mut backend, "call", stdout, stderr);
    }

    if positional.is_empty() && discovery == Some("help") {
        print_call_help(stdout);
        return exit_code::SUCCESS;
    }

    if positional.is_empty() || positional.len() > 2 {
        print_call_usage(stderr);
        return exit_code::USAGE;
    }

    let (action, rest) = match positional[0] {
        "status" | "wait" | "cancel" => (positional[0], &positional[1..]),
        _ => ("call", positional.as_slice()),
    };

    let Some((raw_target, extra)) = rest.split_first() else {
        let _ = writeln!(stderr, "call: missing service or invocation path");
        return exit_code::USAGE;
    };
    let target = raw_target.trim_end_matches('/');
    if target.is_empty() {
        let _ = writeln!(stderr, "call: missing service directory");
        return exit_code::USAGE;
    }

    if action != "call" {
        if !extra.is_empty() || key.is_some() || no_wait || discovery.is_some() {
            let _ = writeln!(stderr, "call: invalid invocation command options");
            return exit_code::USAGE;
        }
        if !target.starts_with('/') {
            let _ = writeln!(stderr, "call: expected an absolute invocation path");
            return exit_code::USAGE;
        }
        if force && output.is_none() {
            let _ = writeln!(stderr, "call: --force requires --output");
            return exit_code::USAGE;
        }
        if matches!(action, "status" | "cancel") && output.is_some() {
            let _ = writeln!(stderr, "call: {action} does not accept --output");
            return exit_code::USAGE;
        }
        if action == "wait"
            && let Some(dest) = output.as_deref()
            && let Err(error) = precheck_output(dest, force)
        {
            let _ = writeln!(stderr, "call: {}: {error}", dest.display());
            return exit_code::REFUSED;
        }
        let mut backend = match Backend::connect(transport) {
            Ok(backend) => backend,
            Err(error) => {
                let _ = writeln!(stderr, "call: {error}");
                return exit_code::REFUSED;
            }
        };
        return match action {
            "status" => read_status(&mut backend, "call", target, stdout, stderr),
            "cancel" => cancel_invocation(&mut backend, "call", target, stderr),
            _ => {
                set_interrupt_state(interrupt, None, Some(target.to_owned()), true);
                wait_for_receipt(
                    &mut backend,
                    "call",
                    target,
                    None,
                    output.as_deref(),
                    force,
                    stderr_is_tty,
                    true,
                    stdout,
                    stderr,
                )
            }
        };
    }

    let service_path = if target.starts_with('/') {
        target.to_owned()
    } else {
        format!("/tools/{target}")
    };
    let action_id = match resolve_action_id(&service_path) {
        Ok(id) => id,
        Err(error) => {
            let _ = writeln!(stderr, "call: {service_path}: {error}");
            return exit_code::USAGE;
        }
    };

    if let Some(kind) = discovery {
        if !extra.is_empty() || output.is_some() || key.is_some() || force || no_wait {
            let _ = writeln!(
                stderr,
                "call: discovery does not accept input or execution options"
            );
            return exit_code::USAGE;
        }
        let mut backend = match Backend::connect(transport) {
            Ok(backend) => backend,
            Err(error) => {
                let _ = writeln!(stderr, "call: {error}");
                return exit_code::REFUSED;
            }
        };
        let spec = match backend.describe_action(&action_id) {
            Ok(spec) => spec,
            Err(error) => {
                let _ = writeln!(stderr, "call: {service_path}: cannot read {kind}: {error}");
                return exit_code::REFUSED;
            }
        };
        if kind == "schema" {
            match serde_json::to_vec(&spec.input_schema) {
                Ok(mut bytes) => {
                    bytes.push(b'\n');
                    let _ = stdout.write_all(&bytes);
                    return exit_code::SUCCESS;
                }
                Err(error) => {
                    let _ = writeln!(stderr, "call: {service_path}: {error}");
                    return exit_code::REFUSED;
                }
            }
        }
        let _ = write!(stdout, "{}", render_help(&spec, &action_id.tool_path()));
        return exit_code::SUCCESS;
    }

    if force && output.is_none() {
        let _ = writeln!(stderr, "call: --force requires --output");
        return exit_code::USAGE;
    }
    if no_wait && output.is_some() {
        let _ = writeln!(stderr, "call: --no-wait cannot be combined with --output");
        return exit_code::USAGE;
    }

    let raw_input = if let Some(inline) = extra.first() {
        inline.as_bytes().to_vec()
    } else {
        if stdin_is_tty {
            let _ = writeln!(stderr, "call: missing JSON input");
            return exit_code::USAGE;
        }
        let mut buf = Vec::new();
        if let Err(error) = stdin
            .take((MAX_CALL_JSON_BYTES + 1) as u64)
            .read_to_end(&mut buf)
        {
            let _ = writeln!(stderr, "call: cannot read JSON from stdin: {error}");
            return exit_code::REFUSED;
        }
        buf
    };
    if raw_input.len() > MAX_CALL_JSON_BYTES {
        let _ = writeln!(stderr, "call: request exceeds 64 KiB");
        return exit_code::USAGE;
    }
    let input = match parse_single_json_value(&raw_input) {
        Ok(value) => value,
        Err(message) => {
            let _ = writeln!(stderr, "call: {message}");
            return exit_code::USAGE;
        }
    };

    let key = key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if key.len() > 128 {
        let _ = writeln!(stderr, "call: request key exceeds 128 bytes");
        return exit_code::USAGE;
    }

    let request = ActionRequest {
        key: Some(key.clone()),
        input: input.clone(),
    };
    let framed_len = serde_json::to_vec(&request)
        .map(|b| b.len() + 1)
        .unwrap_or(MAX_CALL_JSON_BYTES + 1);
    if framed_len > MAX_CALL_JSON_BYTES {
        let _ = writeln!(stderr, "call: framed request exceeds 64 KiB");
        return exit_code::USAGE;
    }

    if let Some(dest) = output.as_deref()
        && let Err(error) = precheck_output(dest, force)
    {
        let _ = writeln!(stderr, "call: {}: {error}", dest.display());
        return exit_code::REFUSED;
    }

    let mut backend = match Backend::connect(transport) {
        Ok(backend) => backend,
        Err(error) => {
            let _ = writeln!(stderr, "call: {error}");
            return exit_code::REFUSED;
        }
    };

    submit_and_maybe_wait(
        &mut backend,
        "call",
        &action_id,
        &key,
        input,
        no_wait,
        output.as_deref(),
        force,
        stderr_is_tty,
        stdout,
        stderr,
        interrupt,
    )
}

#[allow(clippy::too_many_arguments)]
fn submit_and_maybe_wait(
    backend: &mut Backend,
    prefix: &'static str,
    action_id: &ActionId,
    key: &str,
    input: Value,
    no_wait: bool,
    output: Option<&Path>,
    force: bool,
    stderr_is_tty: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    interrupt: Option<&Arc<Mutex<InterruptState>>>,
) -> u8 {
    let request = ActionRequest {
        key: Some(key.to_owned()),
        input,
    };
    set_interrupt_state(interrupt, Some(key.to_owned()), None, false);

    let reply = match backend.invoke_action(action_id, &request) {
        Ok(reply) => reply,
        Err(error) => {
            let _ = writeln!(stderr, "{}: {error}", action_id.tool_path());
            let _ = writeln!(stderr, "{prefix}: request key: {key}");
            return exit_code::REFUSED;
        }
    };

    match reply {
        ActionReply::Async { resource_path, .. } => {
            set_interrupt_state(
                interrupt,
                Some(key.to_owned()),
                Some(resource_path.clone()),
                false,
            );
            if no_wait {
                if let Err(error) = writeln!(stdout, "{resource_path}") {
                    let _ = writeln!(stderr, "{prefix}: {error}");
                    let _ = writeln!(stderr, "{prefix}: request key: {key}");
                    let _ = writeln!(stderr, "{prefix}: invocation: {resource_path}");
                    return exit_code::REFUSED;
                }
                return exit_code::SUCCESS;
            }
            wait_for_receipt(
                backend,
                prefix,
                &resource_path,
                Some(key),
                output,
                force,
                stderr_is_tty,
                false,
                stdout,
                stderr,
            )
        }
        ActionReply::Refused { error, .. } => {
            set_interrupt_state(interrupt, None, None, false);
            print_refusal(&action_id.tool_path(), &error, stderr);
            error_exit_code(error.code)
        }
    }
}

fn list_tools(
    backend: &mut Backend,
    prefix: &str,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match backend.list_actions() {
        Ok(mut ids) => {
            ids.sort();
            for id in ids {
                let _ = writeln!(stdout, "{}", id.tool_path());
            }
            exit_code::SUCCESS
        }
        Err(error) => {
            let _ = writeln!(stderr, "{prefix}: {error}");
            exit_code::REFUSED
        }
    }
}

fn read_status(
    backend: &mut Backend,
    prefix: &str,
    receipt: &str,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match backend.read_path(&format!("{}/status", receipt.trim_end_matches('/'))) {
        Ok(bytes) => {
            let _ = stdout.write_all(&bytes);
            exit_code::SUCCESS
        }
        Err(error) => {
            let _ = writeln!(stderr, "{prefix}: {receipt}: {error}");
            exit_code::REFUSED
        }
    }
}

fn cancel_invocation(
    backend: &mut Backend,
    prefix: &str,
    receipt: &str,
    stderr: &mut dyn Write,
) -> u8 {
    match backend.write_ctl(
        &format!("{}/ctl", receipt.trim_end_matches('/')),
        b"cancel\n",
    ) {
        Ok(_) => exit_code::SUCCESS,
        Err(error) => {
            let _ = writeln!(stderr, "{prefix}: {receipt}: {error}");
            exit_code::REFUSED
        }
    }
}

fn run_invoke_wait(
    backend: &mut Backend,
    args: &[String],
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
            "--ansi-output" | "-o" => {
                let Some(val) = args.get(i + 1) else {
                    let _ = writeln!(stderr, "ansi-invoke: --ansi-output requires a file path");
                    return exit_code::USAGE;
                };
                output = Some(PathBuf::from(val));
                i += 2;
                continue;
            }
            "--ansi-force" | "--force" => force = true,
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
    if let Some(dest) = output.as_deref()
        && let Err(error) = precheck_output(dest, force)
    {
        let _ = writeln!(stderr, "ansi-invoke: {}: {error}", dest.display());
        return exit_code::REFUSED;
    }
    set_interrupt_state(interrupt, None, Some(receipt.clone()), true);
    wait_for_receipt(
        backend,
        "ansi-invoke",
        &receipt,
        None,
        output.as_deref(),
        force,
        stderr_is_tty,
        true,
        stdout,
        stderr,
    )
}

#[allow(clippy::too_many_arguments)]
fn wait_for_receipt(
    backend: &mut Backend,
    prefix: &str,
    receipt: &str,
    key: Option<&str>,
    output: Option<&Path>,
    force: bool,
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
                "{prefix}: invocation: {receipt}; retry {prefix} wait with this path to recover"
            );
        }
        if let Some(k) = key {
            let _ = writeln!(stderr, "{prefix}: request key: {k}");
            let _ = writeln!(stderr, "{prefix}: invocation: {receipt}");
        }
    };

    let result_bytes = match backend.read_path(&format!("{base}/result")) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(stderr, "{prefix}: {receipt}: {error}");
            write_recovery(stderr);
            return exit_code::REFUSED;
        }
    };
    let status_bytes = match backend.read_path(&format!("{base}/status")) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(stderr, "{prefix}: {receipt}: cannot read status: {error}");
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
                stderr_is_tty,
                prefix,
                stdout,
                stderr,
            );
            if code != exit_code::SUCCESS {
                write_recovery(stderr);
            }
            code
        }
        "cancelled" => {
            let _ = stderr.write_all(&result_bytes);
            let _ = writeln!(stderr, "{prefix}: invocation {receipt} was cancelled");
            write_recovery(stderr);
            exit_code::CANCELLED
        }
        _failed_or_unknown => {
            let _ = stderr.write_all(&result_bytes);
            let _ = writeln!(
                stderr,
                "{prefix}: invocation {receipt} ended in state {state}"
            );
            write_recovery(stderr);
            exit_code::FAILED
        }
    }
}

fn parse_single_json_value(bytes: &[u8]) -> Result<Value, String> {
    let mut stream = serde_json::Deserializer::from_slice(bytes).into_iter::<Value>();
    let Some(first) = stream.next() else {
        return Err("input must contain exactly one valid JSON value".to_owned());
    };
    let value = first.map_err(|_| "input must contain exactly one valid JSON value".to_owned())?;
    if stream.next().is_some() {
        return Err("input must contain exactly one valid JSON value".to_owned());
    }
    Ok(value)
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

fn deliver_bytes(
    bytes: &[u8],
    output: Option<&Path>,
    force: bool,
    stderr_is_tty: bool,
    prefix: &str,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    let Some(destination) = output else {
        if let Err(error) = stdout.write_all(bytes).and_then(|()| stdout.flush()) {
            let _ = writeln!(stderr, "{prefix}: stdout write failed: {error}");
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
            let _ = writeln!(stderr, "{prefix}: {}: {error}", destination.display());
            exit_code::REFUSED
        }
    }
}

fn publish_atomic(destination: &Path, bytes: &[u8], force: bool) -> io::Result<()> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(".ansi-call.{}", uuid::Uuid::new_v4()));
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
}

const fn error_exit_code(code: ActionErrorCode) -> u8 {
    match code {
        ActionErrorCode::ValidationFailed | ActionErrorCode::InvalidKey => exit_code::USAGE,
        ActionErrorCode::KeyConflict | ActionErrorCode::NotFound => exit_code::REFUSED,
        ActionErrorCode::Cancelled => exit_code::CANCELLED,
        ActionErrorCode::ExecutionFailed | ActionErrorCode::Internal => exit_code::FAILED,
    }
}

fn print_call_usage(out: &mut dyn Write) {
    let _ = writeln!(
        out,
        "usage: call [-o FILE] [--force] [--key KEY] [--no-wait] SERVICE [JSON]\n       \
         call SERVICE --help|--schema\n       \
         call --list\n       \
         call status|wait|cancel INVOCATION [-o FILE] [--force]"
    );
}

fn print_call_help(out: &mut dyn Write) {
    print_call_usage(out);
    let _ = write!(
        out,
        "\nCall a mounted tool with JSON input and wait for its result.\n\n  \
         -o, --output FILE  Atomically save a successful result; leave stdout empty.\n  \
         --force            Allow atomic replacement of an existing output file.\n  \
         --no-wait          Submit and print the invocation path without waiting.\n  \
         --schema           Print the tool input schema without submitting.\n  \
         --list             List mounted tool paths.\n  \
         --key KEY          Recover the same invocation when repeated with identical input.\n  \
         -h, --help         Show command help, or tool help when SERVICE is supplied.\n  \
         --                 Treat remaining arguments as SERVICE and JSON, not options.\n\n\
         Exit codes: 0 success, 1 failure, 2 invalid input or usage, 3 I/O or refusal, 4 cancelled.\n"
    );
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
