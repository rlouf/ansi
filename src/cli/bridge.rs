//! The shell bridge: runs a staged turn's commands at the person's own zsh
//! prompt.
//!
//! The integrated zsh starts one bridge per shell as a coprocess. The bridge
//! follows each turn the shell submits, fetches the commands the runtime
//! wants run, hands them to the shell over the coprocess pipe, and returns
//! each command's result to the runtime. The shell types the command into
//! its own line editor and runs it there once the person accepts it, so
//! `cd`, exports, functions, and history all behave as if the person had
//! typed it.
//!
//! What comes back to the model is what the command wrote to `~result`, a
//! per-command file the bridge creates and the shell points the named
//! directory at, plus the exit status and cwd. Nothing else is captured:
//! the terminal stays the person's, and the model redirects what it needs
//! to read, the way a person uses a pipe.
//!
//! Messages to the shell are single lines on stdout:
//!
//! - `ready` once the bridge accepts control lines.
//! - `status TEXT` for a transient status line.
//! - `stage REQUEST RECORD COMMAND_FILE RESULT_FILE` to stage the command
//!   stored in `COMMAND_FILE`, with `~result` pointed at `RESULT_FILE`.
//! - `answer FILE` to print the final answer stored in `FILE`.
//! - `error TEXT` for a failure the person should see.
//! - `done OUTCOME` when the turn ends.
//!
//! Lines from the shell arrive on stdin: `follow QUEUE RUN`, `begin REQUEST`,
//! `edited REQUEST FILE`, `reject REQUEST`, `done REQUEST STATUS CWD`, and
//! `cancel`.

use std::cell::RefCell;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::host::{InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext};
use crate::interpreter::{
    InterpreterError, InterpreterEvent, SessionHost as _, StepBudget, TurnOutcome,
};

use super::entry::job_call;
use super::{CliError, session_backend_error};

/// Supplies the integrated shell's command execution policy.
pub(super) fn execution_policy() -> crate::host::interactive::ExternalExecution {
    crate::host::interactive::ExternalExecution {
        instructions: "Each Bash call is offered at the person's own interactive zsh prompt and runs as your tool call only when they submit the unchanged command. They may clear the prompt or run local experiments while you wait; those commands do not return tool results. Submitting a different command that writes to ~result, or explicitly cancelling, interrupts your turn. The working directory, shell variables, exports, and functions persist between calls. Only what a command writes to the file ~result comes back to you, with the exit status and cwd; the terminal itself is the person's. For anything that can fail or that runs for a while, such as builds and tests, use `command |& tee ~result`: you read both streams and the person watches them. Use `command > ~result` when you only need to parse quiet stdout. Never hide stderr from the person: do not write `2>&1 > ~result` or `> ~result 2>&1`; errors must reach their terminal. A bare command returns only its exit status. ~result is a fresh file for every command. Keep commands short and legible, one purpose each, since a person reads each one before it runs. Interactive programs are theirs to drive, so prefer non-interactive flags. \n\nThis turn runs at the person's own prompt, so delegation and ansi ask are unavailable here: do not run ansi 'objective', ansi ask, or ansi answer. If you need a decision from the person, finish your turn with the question as your answer; they will reply in their next turn. Do not run exit, exec, or commands that replace or leave their shell.".to_owned(),
    }
}

/// Result text kept per command before the runner bounds it further.
const RESULT_LIMIT: u64 = 4 * 1024 * 1024;
/// How often the status line may change.
const STATUS_INTERVAL: Duration = Duration::from_millis(500);

/// Types one byte into the controlling terminal's input queue so the line
/// editor's key loop runs once the bridge handler returns: a carriage return
/// accepts the buffer the handler filled, and a byte bound to a no-op widget
/// makes the editor redraw it through its hooks, so syntax highlighting sees
/// the staged command before the person touches a key.
///
/// The shell runs this in its foreground from inside the widget.
///
/// # Errors
///
/// Returns [`CliError`] when there is no controlling terminal or the
/// injection ioctl is refused.
pub(super) fn kick_terminal(byte: u8) -> Result<u8, CliError> {
    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")?;
    ansi_executor::inject_terminal_input(&terminal, byte)?;
    Ok(0)
}

/// Runs the bridge for one integrated shell until that shell closes the pipe.
///
/// # Errors
///
/// Returns [`CliError`] when the scratch directory cannot be created or the
/// runtime cannot be reached.
pub(super) fn run_shell_bridge(
    database: &Path,
    workspace: &Path,
    session: &str,
) -> Result<u8, CliError> {
    let (control_sender, control) = mpsc::channel::<String>();
    std::thread::Builder::new()
        .name("ansi-bridge-control".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else {
                    break;
                };
                if control_sender.send(line).is_err() {
                    break;
                }
            }
        })?;
    let bridge = Rc::new(RefCell::new(Bridge {
        out: io::stdout(),
        control,
        pending: None,
        announced_commands: Vec::new(),
        last_status: None,
        answer: None,
        session: session.to_owned(),
        scratch: tempfile::Builder::new().prefix("ansi-bridge-").tempdir()?,
        cancel_requested: false,
    }));
    bridge.borrow_mut().send("ready")?;
    loop {
        let line = {
            let bridge = bridge.borrow();
            bridge.control.recv()
        };
        let Ok(line) = line else {
            return Ok(0);
        };
        let mut parts = line.split_whitespace();
        if parts.next() != Some("follow") {
            continue;
        }
        let (Some(queue), Some(run)) = (parts.next(), parts.next()) else {
            continue;
        };
        if let Err(error) = follow_turn(
            &bridge,
            database,
            workspace,
            session,
            queue.to_owned(),
            run.to_owned(),
        ) {
            let mut bridge = bridge.borrow_mut();
            bridge.send(&format!("error {}", one_line(&error.to_string())))?;
            bridge.send("done failed")?;
        }
    }
}

struct Staged {
    request: String,
    /// Where the command's `~result` points.
    result: PathBuf,
    started: bool,
    /// The runtime has been told the command is running.
    reported_start: bool,
    began: Instant,
    finished: Option<(i64, String)>,
    /// The person cleared the staged line instead of running it.
    rejected: bool,
    /// What the person ran when they changed the staged text first.
    edited: Option<String>,
}

struct Bridge {
    out: io::Stdout,
    control: mpsc::Receiver<String>,
    pending: Option<Staged>,
    announced_commands: Vec<String>,
    last_status: Option<(String, Instant)>,
    answer: Option<String>,
    session: String,
    scratch: tempfile::TempDir,
    /// The shell asked for the running turn to be cancelled.
    cancel_requested: bool,
}

impl Bridge {
    fn flush_commentary(&mut self) -> io::Result<()> {
        if let Some(text) = self.answer.take()
            && !text.is_empty()
        {
            let path = self.spill("commentary", &text)?;
            self.send(&format!("commentary {}", path.display()))?;
        }
        Ok(())
    }

    fn send(&mut self, line: &str) -> io::Result<()> {
        let mut out = self.out.lock();
        writeln!(out, "{line}")?;
        out.flush()
    }

    fn status(&mut self, text: &str) -> io::Result<()> {
        let now = Instant::now();
        if let Some((last, at)) = &self.last_status
            && (last == text || now.duration_since(*at) < STATUS_INTERVAL)
        {
            return Ok(());
        }
        self.last_status = Some((text.to_owned(), now));
        self.send(&format!("status {text}"))
    }

    fn spill(&self, name: &str, text: &str) -> io::Result<PathBuf> {
        let path = self
            .scratch
            .path()
            .join(format!("{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&path, text)?;
        Ok(path)
    }

    fn ingest_control(&mut self) -> io::Result<()> {
        loop {
            let line = match self.control.try_recv() {
                Ok(line) => line,
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(io::Error::other("the shell closed the bridge"));
                }
            };
            let mut parts = line.splitn(4, ' ');
            match (parts.next(), parts.next()) {
                (Some("begin"), Some(request)) => {
                    if let Some(pending) = &mut self.pending
                        && pending.request == request
                    {
                        pending.started = true;
                    }
                }
                (Some("cancel"), _request) => {
                    self.cancel_requested = true;
                }
                (Some("reject"), Some(request)) => {
                    if let Some(pending) = &mut self.pending
                        && pending.request == request
                    {
                        pending.rejected = true;
                        pending.finished = Some((-1, String::new()));
                    }
                }
                (Some("edited"), Some(request)) => {
                    let path = parts.next().unwrap_or_default();
                    let edited = std::fs::read_to_string(path).unwrap_or_default();
                    let _removed = std::fs::remove_file(path);
                    if let Some(pending) = &mut self.pending
                        && pending.request == request
                    {
                        pending.edited = Some(edited.trim_end_matches('\n').to_owned());
                    }
                }
                (Some("done"), Some(request)) => {
                    let status = parts
                        .next()
                        .and_then(|status| status.parse::<i64>().ok())
                        .unwrap_or(-1);
                    let cwd = parts.next().unwrap_or_default().to_owned();
                    if let Some(pending) = &mut self.pending
                        && pending.request == request
                    {
                        pending.finished = Some((status, cwd));
                    }
                }
                _ => {}
            }
        }
    }
}

fn follow_turn(
    bridge: &Rc<RefCell<Bridge>>,
    database: &Path,
    workspace: &Path,
    session: &str,
    queue: String,
    run: String,
) -> Result<(), CliError> {
    let socket = super::serve::ensure_job_runtime(workspace, database)?;
    let client = crate::host::IpcClient::connect(&socket).map_err(session_backend_error)?;
    let mut host = InteractiveHost::attach(
        InteractiveConfig {
            model: None,
            workspace: workspace.to_path_buf(),
            database: database.to_path_buf(),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: Some(session.to_owned()),
            name: None,
            step_budget: StepBudget::Unlimited,
        },
        &socket,
    )
    .map_err(session_backend_error)?;
    host.configure_invocation(
        InvocationContext::Shell {
            cwd: std::env::current_dir()?,
            strict_filter: false,
            external_execution: Some(execution_policy()),
        },
        None,
    )
    .map_err(session_backend_error)?;
    let job = serde_json::json!({"queue_item_id": queue, "run_id": run, "objective": ""});
    let poll_bridge = Rc::clone(bridge);
    let poll_client = &client;
    let cancellation = host.cancellation_flag();
    let mut poll = move || -> Result<(), InterpreterError> {
        let mut bridge = poll_bridge.borrow_mut();
        bridge.ingest_control().map_err(interpreter_error)?;
        if bridge.cancel_requested {
            cancellation.store(true, std::sync::atomic::Ordering::SeqCst);
            return Ok(());
        }
        service_staged(&mut bridge, poll_client).map_err(interpreter_error)?;
        Ok(())
    };
    let emit_bridge = Rc::clone(bridge);
    let mut rendering: io::Result<()> = Ok(());
    let mut emit = |event: InterpreterEvent| {
        if rendering.is_err() {
            return;
        }
        let mut bridge = emit_bridge.borrow_mut();
        rendering = render(&mut bridge, event);
    };
    let result = host.follow_job(&job, &mut poll, &mut emit);
    let mut bridge = bridge.borrow_mut();
    if let Some(pending) = bridge.pending.take() {
        let _cancelled = job_call(
            &client,
            serde_json::json!({"action": "execution_cancel", "id": bridge.session, "request": pending.request}),
        );
    }
    bridge.last_status = None;
    bridge.cancel_requested = false;
    bridge.announced_commands.clear();
    rendering?;
    result.map_err(session_backend_error)?;
    Ok(())
}

fn render(bridge: &mut Bridge, event: InterpreterEvent) -> io::Result<()> {
    match event {
        InterpreterEvent::Activity(activity) => {
            let seconds = activity.elapsed_millis / 1000;
            let text = match activity.kind {
                crate::interpreter::ActivityKind::Thinking { .. } => {
                    format!("thinking · {seconds}s")
                }
                crate::interpreter::ActivityKind::Running => String::new(),
            };
            bridge.status(&text)
        }
        InterpreterEvent::AssistantText(text) => {
            bridge.answer = Some(text);
            Ok(())
        }
        InterpreterEvent::ShellCommand(command) => {
            bridge.flush_commentary()?;
            bridge.announced_commands.push(command);
            Ok(())
        }
        InterpreterEvent::ActionStarted(_) => bridge.flush_commentary(),
        InterpreterEvent::Error(text) | InterpreterEvent::Notice(text) => {
            let line = format!("error {}", one_line(&text));
            bridge.send(&line)
        }
        InterpreterEvent::TurnFinished { outcome, .. } => {
            if let Some(answer) = bridge.answer.take()
                && !answer.is_empty()
            {
                let path = bridge.spill("answer", &answer)?;
                bridge.send(&format!("answer {}", path.display()))?;
            }
            let outcome = match outcome {
                TurnOutcome::Succeeded => "succeeded",
                TurnOutcome::Failed => "failed",
                TurnOutcome::Blocked => "blocked",
                TurnOutcome::Cancelled => "cancelled",
            };
            bridge.send(&format!("done {outcome}"))
        }
        InterpreterEvent::TurnStarted { .. }
        | InterpreterEvent::AssistantDelta(_)
        | InterpreterEvent::ActionFinished(_)
        | InterpreterEvent::CommandResult(_)
        | InterpreterEvent::ActivityFinished(_)
        | InterpreterEvent::FileEdited(_)
        | InterpreterEvent::Status(_)
        | InterpreterEvent::Inspection(_) => Ok(()),
    }
}

/// Fetches the next command the runtime wants staged, and posts the result
/// of the one that finished.
fn service_staged(bridge: &mut Bridge, client: &crate::host::IpcClient) -> io::Result<()> {
    if let Some(pending) = &mut bridge.pending {
        if pending.started && !pending.reported_start {
            pending.reported_start = true;
            job_call(
                client,
                serde_json::json!({"action": "execution_started", "id": bridge.session, "request": pending.request}),
            )
            .map_err(|error| io::Error::other(error.to_string()))?;
        }
        let Some((status, cwd)) = pending.finished.clone() else {
            return Ok(());
        };
        let pending = bridge.pending.take().expect("checked above");
        let (output, written) = read_result(&pending.result)?;
        let output = if written {
            output
        } else {
            "[nothing was written to ~result; to read the output, run: command |& tee ~result]"
                .to_owned()
        };
        let error = if pending.rejected || pending.edited.is_some() {
            Some("the command was replaced or rejected by the person")
        } else {
            None
        };
        let _removed = std::fs::remove_file(&pending.result);
        job_call(
            client,
            serde_json::json!({
                "action": "execution_result",
                "id": bridge.session,
                "request": pending.request,
                "cwd": cwd,
                "error": error,
                "output": {
                    "status": status,
                    "stdout": output,
                    "stderr": "",
                    "timed_out": false,
                    "duration_ms": u64::try_from(pending.began.elapsed().as_millis()).unwrap_or(u64::MAX),
                },
            }),
        )
        .map_err(|error| io::Error::other(error.to_string()))?;
        return Ok(());
    }
    let value = job_call(
        client,
        serde_json::json!({"action": "execution_requests", "id": bridge.session}),
    )
    .map_err(|error| io::Error::other(error.to_string()))?;
    let Some(request) = value["requests"]
        .as_array()
        .and_then(|requests| requests.first())
    else {
        return Ok(());
    };
    let id = request["request_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let record = request["record_id"].as_str().unwrap_or_default().to_owned();
    let command = request["command"].as_str().unwrap_or_default();
    if id.is_empty() || command.is_empty() {
        return Ok(());
    }
    let mut announced = None;
    for (index, announced_command) in bridge.announced_commands.iter().enumerate() {
        if announced_command == command {
            announced = Some(index);
            break;
        }
    }
    let Some(announced) = announced else {
        return Ok(());
    };
    bridge.announced_commands.remove(announced);
    let path = bridge.spill("command", command)?;
    let result = bridge.spill("result", "")?;
    job_call(
        client,
        serde_json::json!({"action": "execution_accepted", "id": bridge.session, "request": id}),
    )
    .map_err(|error| io::Error::other(error.to_string()))?;
    bridge.pending = Some(Staged {
        request: id.clone(),
        result: result.clone(),
        started: false,
        reported_start: false,
        began: Instant::now(),
        finished: None,
        rejected: false,
        edited: None,
    });
    bridge.send(&format!(
        "stage {id} {record} {} {}",
        path.display(),
        result.display()
    ))
}

/// Reads what a command left in its `~result`, and whether it wrote at all.
fn read_result(path: &Path) -> io::Result<(String, bool)> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((String::new(), false));
        }
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(RESULT_LIMIT).read_to_end(&mut bytes)?;
    let written = !bytes.is_empty();
    Ok((String::from_utf8_lossy(&bytes).into_owned(), written))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn interpreter_error(error: io::Error) -> InterpreterError {
    InterpreterError::from(crate::transcript::SessionError::invalid(error.to_string()))
}
