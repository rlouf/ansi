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
//! The lines exchanged with the line editor are defined by
//! [`PromptLink`](crate::ui::terminal::PromptLink); this module decides
//! what to stage and reports results to the runtime.

use std::cell::RefCell;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Instant;

use crate::host::{
    InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext, JobRef,
};
use crate::interpreter::{
    InterpreterError, InterpreterEvent, SessionHost as _, StepBudget, TurnOutcome,
};
use crate::ui::terminal::{ControlLine, PromptLink, control_lines, parse_control, parse_follow};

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
    let control = control_lines()?;
    let bridge = Rc::new(RefCell::new(Bridge::new(session.to_owned())?));
    bridge.borrow_mut().link.ready()?;
    loop {
        let Ok(line) = control.recv() else {
            return Ok(0);
        };
        let Some((queue, run)) = parse_follow(&line) else {
            continue;
        };
        if let Err(error) = follow_turn(&bridge, &control, database, workspace, session, queue, run)
        {
            let mut bridge = bridge.borrow_mut();
            bridge.link.error(&error.to_string())?;
            bridge.link.done(TurnOutcome::Failed)?;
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
    /// The shell rejected the command before execution.
    FailedBeforeExecution { status: i64, cwd: String },
}

/// One shell's bridge: the link to its line editor and the turn in flight.
struct Bridge {
    link: PromptLink,
    session: String,
    pending: Option<Staged>,
    announced_commands: Vec<String>,
    /// The shell asked for the running turn to be cancelled.
    cancel_requested: bool,
}

impl Bridge {
    fn new(session: String) -> io::Result<Self> {
        Ok(Self {
            link: PromptLink::open()?,
            session,
            pending: None,
            announced_commands: Vec::new(),
            cancel_requested: false,
        })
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
            | ControlLine::Failed { request, .. }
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
            ControlLine::Failed {
                request: _request,
                status,
                cwd,
            } => {
                self.disposition = Some(Disposition::FailedBeforeExecution { status, cwd });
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
    let mut host = attach_bridge_host(&client, workspace, database, session)?;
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
        if let InterpreterEvent::ShellCommand(command) = &event {
            bridge.announced_commands.push(command.clone());
        }
        rendering = bridge.link.render(&event);
    };
    let result = host.follow_job(&job, &mut poll, &mut emit);
    let mut bridge = bridge.borrow_mut();
    if let Some(pending) = bridge.pending.take() {
        let _cancelled = client.call(JobAction::ExecutionCancel {
            id: &bridge.session,
            request: &pending.request,
        });
    }
    bridge.link.reset();
    bridge.cancel_requested = false;
    bridge.announced_commands.clear();
    rendering?;
    result.map_err(session_backend_error)?;
    Ok(())
}

/// Attaches to the session at the runtime with the shell execution policy.
fn attach_bridge_host(
    client: &JobClient,
    workspace: &Path,
    database: &Path,
    session: &str,
) -> Result<InteractiveHost, CliError> {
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
    Ok(host)
}

/// Reports on the staged command while there is one, otherwise stages the
/// next command the runtime wants.
fn service_staged(bridge: &mut Bridge, client: &JobClient) -> io::Result<()> {
    if bridge.pending.is_some() {
        return report_staged(bridge, client);
    }
    stage_next(bridge, client)
}

/// Tells the runtime the staged command started and, once the person is
/// done with it, what it left behind.
fn report_staged(bridge: &mut Bridge, client: &JobClient) -> io::Result<()> {
    let Some(pending) = &mut bridge.pending else {
        return Ok(());
    };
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
    report_result(&bridge.session, client, &pending, disposition)
}

fn report_result(
    session: &str,
    client: &JobClient,
    pending: &Staged,
    disposition: Disposition,
) -> io::Result<()> {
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
        Disposition::FailedBeforeExecution { status, cwd } => (
            status,
            cwd,
            Some(
                "zsh rejected the command before execution (parsing or expansion failed). No command output was captured. Correct the shell syntax and retry.",
            ),
        ),
    };
    let _removed = std::fs::remove_file(&pending.result);
    client
        .call(JobAction::ExecutionResult {
            id: session,
            request: &pending.request,
            cwd: &cwd,
            error,
            output: ExecutionOutput {
                status,
                stdout: &output,
                stderr: "",
                duration_ms: u64::try_from(pending.began.elapsed().as_millis()).unwrap_or(u64::MAX),
            },
        })
        .map_err(io::Error::other)?;
    Ok(())
}

/// Offers the runtime's next request at the prompt, once the model has
/// announced the same command in the transcript.
fn stage_next(bridge: &mut Bridge, client: &JobClient) -> io::Result<()> {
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
    client
        .call(JobAction::ExecutionAccepted {
            id: &bridge.session,
            request: &id,
        })
        .map_err(io::Error::other)?;
    let result = bridge.link.stage(&id, &record, command)?;
    bridge.pending = Some(Staged::new(id, result));
    Ok(())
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

fn interpreter_error(error: io::Error) -> InterpreterError {
    InterpreterError::from(crate::transcript::SessionError::invalid(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{ControlLine, Disposition, Progress, Staged};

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
