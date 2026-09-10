//! The bridge's pipe to the integrated zsh's line editor.
//!
//! The shell starts the bridge as a coprocess and watches its stdout from
//! the line editor. Messages to the shell are single lines:
//!
//! - `ready` once the bridge accepts control lines.
//! - `status TEXT` for a transient status line.
//! - `stage REQUEST RECORD COMMAND_FILE RESULT_FILE` to stage the command
//!   stored in `COMMAND_FILE`, with `~result` pointed at `RESULT_FILE`.
//! - `commentary FILE` to print what the model said before an action.
//! - `answer FILE` to print the final answer stored in `FILE`.
//! - `error TEXT` for a failure the person should see.
//! - `done OUTCOME` when the turn ends.
//!
//! Lines from the shell arrive on stdin: `follow QUEUE RUN`, `begin REQUEST`,
//! `edited REQUEST FILE`, `reject REQUEST`, `done REQUEST STATUS CWD`, and
//! `cancel`.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::interpreter::{ActivityKind, InterpreterEvent, TurnOutcome};

/// How often the status line may change.
const STATUS_INTERVAL: Duration = Duration::from_millis(500);

/// The bridge's end of the pipe: writes the lines above and keeps the
/// files they point at.
pub(crate) struct PromptLink {
    out: io::Stdout,
    scratch: tempfile::TempDir,
    last_status: Option<(String, Instant)>,
    answer: Option<String>,
}

impl PromptLink {
    /// Opens the link on stdout with a scratch directory for spilled text.
    ///
    /// # Errors
    ///
    /// Returns the error of creating the scratch directory.
    pub(crate) fn open() -> io::Result<Self> {
        Ok(Self {
            out: io::stdout(),
            scratch: tempfile::Builder::new().prefix("ansi-bridge-").tempdir()?,
            last_status: None,
            answer: None,
        })
    }

    /// Tells the shell the bridge accepts control lines.
    pub(crate) fn ready(&mut self) -> io::Result<()> {
        self.send("ready")
    }

    /// Shows the person a failure, on one line.
    pub(crate) fn error(&mut self, text: &str) -> io::Result<()> {
        self.send(&format!("error {}", one_line(text)))
    }

    /// Ends the turn with its outcome.
    pub(crate) fn done(&mut self, outcome: TurnOutcome) -> io::Result<()> {
        let outcome = match outcome {
            TurnOutcome::Succeeded => "succeeded",
            TurnOutcome::Failed => "failed",
            TurnOutcome::Blocked => "blocked",
            TurnOutcome::Cancelled => "cancelled",
        };
        self.send(&format!("done {outcome}"))
    }

    /// Stages `command` at the prompt for `request`, and returns the file
    /// the shell points `~result` at.
    ///
    /// # Errors
    ///
    /// Returns the error of writing the files or the line.
    pub(crate) fn stage(
        &mut self,
        request: &str,
        record: &str,
        command: &str,
    ) -> io::Result<PathBuf> {
        let path = self.spill("command", command)?;
        let result = self.spill("result", "")?;
        self.send(&format!(
            "stage {request} {record} {} {}",
            path.display(),
            result.display()
        ))?;
        Ok(result)
    }

    /// Forgets the throttled status so the next turn starts fresh.
    pub(crate) fn reset(&mut self) {
        self.last_status = None;
        self.answer = None;
    }

    /// Renders one event: the status while the model thinks, what it said
    /// before an action as commentary, and the answer and outcome at the end.
    ///
    /// # Errors
    ///
    /// Returns the error of writing to the shell.
    pub(crate) fn render(&mut self, event: &InterpreterEvent) -> io::Result<()> {
        match event {
            InterpreterEvent::Activity(activity) => {
                let seconds = activity.elapsed_millis / 1000;
                let text = match activity.kind {
                    ActivityKind::Thinking { attempt: _attempt } => {
                        format!("thinking · {seconds}s")
                    }
                    ActivityKind::Running => String::new(),
                };
                self.status(&text)
            }
            InterpreterEvent::AssistantText(text) => {
                self.answer = Some(text.clone());
                Ok(())
            }
            InterpreterEvent::ShellCommand(_) | InterpreterEvent::ActionStarted(_) => {
                self.flush_commentary()
            }
            InterpreterEvent::Error(text) | InterpreterEvent::Notice(text) => self.error(text),
            InterpreterEvent::TurnFinished {
                turn: _,
                outcome,
                steps: _,
                elapsed_millis: _,
            } => {
                if let Some(answer) = self.answer.take()
                    && !answer.is_empty()
                {
                    let path = self.spill("answer", &answer)?;
                    self.send(&format!("answer {}", path.display()))?;
                }
                self.done(*outcome)
            }
            InterpreterEvent::TurnStarted { turn: _, input: _ }
            | InterpreterEvent::AssistantDelta(_)
            | InterpreterEvent::ActionFinished(_)
            | InterpreterEvent::CommandResult(_)
            | InterpreterEvent::ActivityFinished(_)
            | InterpreterEvent::FileEdited(_)
            | InterpreterEvent::Status(_)
            | InterpreterEvent::Inspection(_) => Ok(()),
        }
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
}

/// Reads the shell's control lines from stdin on a background thread.
///
/// The receiver disconnects when the shell closes the pipe.
///
/// # Errors
///
/// Returns the error of starting the reader thread.
pub(crate) fn control_lines() -> io::Result<mpsc::Receiver<String>> {
    let (sender, receiver) = mpsc::channel::<String>();
    std::thread::Builder::new()
        .name("ansi-bridge-control".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else {
                    break;
                };
                if sender.send(line).is_err() {
                    break;
                }
            }
        })?;
    Ok(receiver)
}

/// Parses `follow QUEUE RUN` into the queue item and run to follow.
pub(crate) fn parse_follow(line: &str) -> Option<(String, String)> {
    let mut parts = line.split_whitespace();
    if parts.next() != Some("follow") {
        return None;
    }
    let (Some(queue), Some(run)) = (parts.next(), parts.next()) else {
        return None;
    };
    Some((queue.to_owned(), run.to_owned()))
}

/// One line the shell sent about a staged command, or a cancellation.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ControlLine {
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
    Failed {
        request: String,
        status: i64,
        cwd: String,
    },
    Done {
        request: String,
        status: i64,
        cwd: String,
    },
}

/// Parses `begin REQUEST`, `cancel`, `reject REQUEST`, `edited REQUEST FILE`,
/// and `done REQUEST STATUS CWD`; anything else is ignored.
pub(crate) fn parse_control(line: &str) -> Option<ControlLine> {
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
        "done" | "failed" => {
            let status = parts
                .next()
                .and_then(|status| status.parse::<i64>().ok())
                .unwrap_or(-1);
            let cwd = parts.next().unwrap_or_default().to_owned();
            Some(if command == "failed" {
                ControlLine::Failed {
                    request,
                    status,
                    cwd,
                }
            } else {
                ControlLine::Done {
                    request,
                    status,
                    cwd,
                }
            })
        }
        _other => None,
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::{ControlLine, one_line, parse_control, parse_follow};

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
    fn follow_lines_name_the_queue_item_and_run() {
        assert_eq!(
            parse_follow("follow q-1 run-1"),
            Some(("q-1".to_owned(), "run-1".to_owned()))
        );
        assert_eq!(parse_follow("follow q-1"), None);
        assert_eq!(parse_follow("begin q-1 run-1"), None);
    }

    #[test]
    fn errors_are_flattened_to_one_line() {
        assert_eq!(one_line("a\n  b\t c"), "a b c");
    }
}
