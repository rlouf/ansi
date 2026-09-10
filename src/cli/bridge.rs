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

use crate::host::{
    InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext, JobRef,
};
use crate::interpreter::{
    InterpreterError, InterpreterEvent, SessionHost as _, StepBudget, TurnOutcome,
};

use super::job_client::{ExecutionOutput, JobAction, JobClient};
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
    let bridge = Rc::new(RefCell::new(Bridge::new(session.to_owned())?));
    bridge.borrow_mut().send("ready")?;
    loop {
        let Ok(line) = control.recv() else {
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
            &control,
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

/// A command the runtime asked for and the shell has at its prompt.
struct Staged {
    request: String,
    /// Where the command's `~result` points.
    result: PathBuf,
    progress: Progress,
    began: Instant,
    /// What the person ran when they changed the staged text first.
    edited: Option<String>,
    disposition: Option<Disposition>,
}

/// How far a staged command has come.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Progress {
    /// Typed at the prompt, waiting for the person.
    Staged,
    /// The person pressed Enter; the runtime has not heard yet.
    Started,
    /// The runtime knows the command is running.
    StartReported,
}

/// What the person did with a staged command, as the shell reported it.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Disposition {
    /// Ran unchanged, with this exit status and final working directory.
    Ran { status: i64, cwd: String },
    /// Changed before running; the status and directory are of what ran instead.
    Replaced { status: i64, cwd: String },
    /// Cleared from the prompt without running.
    Rejected,
}

/// One line the shell sent on the control pipe.
#[derive(Debug, Eq, PartialEq)]
enum ControlLine {
    Begin {
        request: String,
    },
    Cancel,
    Reject {
        request: String,
    },
    Edited {
        request: String,
        path: String,
    },
    Done {
        request: String,
        status: i64,
        cwd: String,
    },
}

/// Parses `begin REQUEST`, `cancel`, `reject REQUEST`, `edited REQUEST FILE`,
/// and `done REQUEST STATUS CWD`; anything else is ignored.
fn parse_control(line: &str) -> Option<ControlLine> {
    let mut parts = line.splitn(4, ' ');
    let command = parts.next()?;
    if command == "cancel" {
        return Some(ControlLine::Cancel);
    }
    let request = parts.next()?.to_owned();
    match command {
        "begin" => Some(ControlLine::Begin { request }),
        "reject" => Some(ControlLine::Reject { request }),
        "edited" => Some(ControlLine::Edited {
            request,
            path: parts.next().unwrap_or_default().to_owned(),
        }),
        "done" => {
            let status = parts
                .next()
                .and_then(|status| status.parse::<i64>().ok())
                .unwrap_or(-1);
            let cwd = parts.next().unwrap_or_default().to_owned();
            Some(ControlLine::Done {
                request,
                status,
                cwd,
            })
        }
        _other => None,
    }
}

struct Bridge {
    out: io::Stdout,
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
    fn new(session: String) -> io::Result<Self> {
        Ok(Self {
            out: io::stdout(),
            pending: None,
            announced_commands: Vec::new(),
            last_status: None,
            answer: None,
            session,
            scratch: tempfile::Builder::new().prefix("ansi-bridge-").tempdir()?,
            cancel_requested: false,
        })
    }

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

    /// Applies every control line the shell has sent so far.
    fn ingest_control(&mut self, control: &mpsc::Receiver<String>) -> io::Result<()> {
        loop {
            let line = match control.try_recv() {
                Ok(line) => line,
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(io::Error::other("the shell closed the bridge"));
                }
            };
            let Some(line) = parse_control(&line) else {
                continue;
            };
            self.apply(line);
        }
    }

    fn apply(&mut self, line: ControlLine) {
        let request = match &line {
            ControlLine::Cancel => {
                self.cancel_requested = true;
                return;
            }
            ControlLine::Begin { request }
            | ControlLine::Reject { request }
            | ControlLine::Edited { request, .. }
            | ControlLine::Done { request, .. } => request.clone(),
        };
        let Some(pending) = &mut self.pending else {
            return;
        };
        if pending.request != request {
            return;
        }
        pending.apply(line);
    }
}

impl Staged {
    fn new(request: String, result: PathBuf) -> Self {
        Self {
            request,
            result,
            progress: Progress::Staged,
            began: Instant::now(),
            edited: None,
            disposition: None,
        }
    }

    fn apply(&mut self, line: ControlLine) {
        match line {
            ControlLine::Begin { request: _request } => {
                if self.progress == Progress::Staged {
                    self.progress = Progress::Started;
                }
            }
            ControlLine::Reject { request: _request } => {
                self.disposition = Some(Disposition::Rejected);
            }
            ControlLine::Edited {
                request: _request,
                path,
            } => {
                let edited = std::fs::read_to_string(&path).unwrap_or_default();
                let _removed = std::fs::remove_file(&path);
                self.edited = Some(edited.trim_end_matches('\n').to_owned());
            }
            ControlLine::Done {
                request: _request,
                status,
                cwd,
            } => {
                self.disposition = Some(if self.edited.is_some() {
                    Disposition::Replaced { status, cwd }
                } else {
                    Disposition::Ran { status, cwd }
                });
            }
            ControlLine::Cancel => {}
        }
    }
}

fn follow_turn(
    bridge: &Rc<RefCell<Bridge>>,
    control: &mpsc::Receiver<String>,
    database: &Path,
    workspace: &Path,
    session: &str,
    queue: String,
    run: String,
) -> Result<(), CliError> {
    let client = JobClient::ensure(workspace, database)?;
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
        client.socket(),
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
    let job = JobRef {
        queue_item_id: queue,
        run_id: run,
        objective: String::new(),
    };
    let poll_bridge = Rc::clone(bridge);
    let poll_client = &client;
    let cancellation = host.cancellation_flag();
    let mut poll = move || -> Result<(), InterpreterError> {
        let mut bridge = poll_bridge.borrow_mut();
        bridge.ingest_control(control).map_err(interpreter_error)?;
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
        let _cancelled = client.call(JobAction::ExecutionCancel {
            id: &bridge.session,
            request: &pending.request,
        });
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
fn service_staged(bridge: &mut Bridge, client: &JobClient) -> io::Result<()> {
    if let Some(pending) = &mut bridge.pending {
        if pending.progress == Progress::Started {
            pending.progress = Progress::StartReported;
            client
                .call(JobAction::ExecutionStarted {
                    id: &bridge.session,
                    request: &pending.request,
                })
                .map_err(io::Error::other)?;
        }
        let Some(disposition) = pending.disposition.take() else {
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
        let replaced = "the command was replaced or rejected by the person";
        let (status, cwd, error) = match disposition {
            Disposition::Ran { status, cwd } => (status, cwd, None),
            Disposition::Replaced { status, cwd } => (status, cwd, Some(replaced)),
            Disposition::Rejected => (-1, String::new(), Some(replaced)),
        };
        let _removed = std::fs::remove_file(&pending.result);
        client
            .call(JobAction::ExecutionResult {
                id: &bridge.session,
                request: &pending.request,
                cwd: &cwd,
                error,
                output: ExecutionOutput {
                    status,
                    stdout: &output,
                    stderr: "",
                    duration_ms: u64::try_from(pending.began.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                },
            })
            .map_err(io::Error::other)?;
        return Ok(());
    }
    let value = client
        .call(JobAction::ExecutionRequests {
            id: &bridge.session,
        })
        .map_err(io::Error::other)?;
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
    client
        .call(JobAction::ExecutionAccepted {
            id: &bridge.session,
            request: &id,
        })
        .map_err(io::Error::other)?;
    bridge.pending = Some(Staged::new(id.clone(), result.clone()));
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

#[cfg(test)]
mod tests {
    use super::{ControlLine, Disposition, Progress, Staged, parse_control};

    #[test]
    fn control_lines_parse_into_their_parts() {
        assert_eq!(
            parse_control("begin req-1"),
            Some(ControlLine::Begin {
                request: "req-1".to_owned()
            })
        );
        assert_eq!(parse_control("cancel"), Some(ControlLine::Cancel));
        assert_eq!(
            parse_control("edited req-1 /tmp/edit"),
            Some(ControlLine::Edited {
                request: "req-1".to_owned(),
                path: "/tmp/edit".to_owned()
            })
        );
        assert_eq!(
            parse_control("done req-1 0 /home/me/with space"),
            Some(ControlLine::Done {
                request: "req-1".to_owned(),
                status: 0,
                cwd: "/home/me/with space".to_owned()
            })
        );
        assert_eq!(
            parse_control("done req-1 nope"),
            Some(ControlLine::Done {
                request: "req-1".to_owned(),
                status: -1,
                cwd: String::new()
            })
        );
        assert_eq!(parse_control("begin"), None);
        assert_eq!(parse_control("follow q r"), None);
        assert_eq!(parse_control(""), None);
    }

    #[test]
    fn a_staged_command_tracks_its_start_and_disposition() {
        let mut staged = Staged::new("req-1".to_owned(), "/tmp/result".into());
        assert_eq!(staged.progress, Progress::Staged);
        staged.apply(ControlLine::Begin {
            request: "req-1".to_owned(),
        });
        assert_eq!(staged.progress, Progress::Started);
        staged.apply(ControlLine::Done {
            request: "req-1".to_owned(),
            status: 2,
            cwd: "/work".to_owned(),
        });
        assert_eq!(
            staged.disposition,
            Some(Disposition::Ran {
                status: 2,
                cwd: "/work".to_owned()
            })
        );
        let mut rejected = Staged::new("req-2".to_owned(), "/tmp/result".into());
        rejected.apply(ControlLine::Reject {
            request: "req-2".to_owned(),
        });
        assert_eq!(rejected.disposition, Some(Disposition::Rejected));
    }

    #[test]
    fn an_edited_command_is_reported_as_replaced() {
        let scratch = tempfile::tempdir().unwrap();
        let edit = scratch.path().join("edit");
        std::fs::write(&edit, "ls -la\n").unwrap();
        let mut staged = Staged::new("req-1".to_owned(), "/tmp/result".into());
        staged.apply(ControlLine::Edited {
            request: "req-1".to_owned(),
            path: edit.display().to_string(),
        });
        assert_eq!(staged.edited.as_deref(), Some("ls -la"));
        assert!(!edit.exists());
        staged.apply(ControlLine::Done {
            request: "req-1".to_owned(),
            status: 0,
            cwd: "/work".to_owned(),
        });
        assert_eq!(
            staged.disposition,
            Some(Disposition::Replaced {
                status: 0,
                cwd: "/work".to_owned()
            })
        );
    }
}
