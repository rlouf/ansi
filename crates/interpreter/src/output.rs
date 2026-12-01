//! Compact command output summaries and duration formatting.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Classifies the process outcome recorded for a command.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CommandOutcome {
    /// Indicates a process that returned exit code zero.
    Succeeded,
    /// Indicates a process that returned a nonzero exit code.
    Failed,
    /// Indicates a process terminated after exceeding its deadline.
    TimedOut,
    /// Indicates a process terminated without an exit code.
    Signalled,
}

/// Summarizes one command while retaining bounded evidence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommandResult {
    /// Stores the classified process outcome.
    pub outcome: CommandOutcome,
    /// Stores the process exit code when one was available.
    pub exit_code: Option<i32>,
    /// Stores wall-clock execution time in milliseconds.
    pub duration_millis: u64,
    /// Stores the number of lines retained by the semantic observation.
    pub captured_lines: usize,
    /// Reports whether either output stream exceeded its capture bound.
    pub capture_truncated: bool,
    /// Stores a deterministic bounded excerpt for the default transcript.
    pub excerpt: Vec<String>,
}

impl CommandResult {
    /// Renders the compact outcome and its retained evidence.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi_interpreter::{CommandOutcome, CommandResult};
    ///
    /// let result = CommandResult {
    ///     outcome: CommandOutcome::Failed,
    ///     exit_code: Some(1),
    ///     duration_millis: 2_000,
    ///     captured_lines: 12,
    ///     capture_truncated: false,
    ///     excerpt: vec!["error: failed".to_owned()],
    /// };
    /// assert!(result.rendered().starts_with("failed · exit 1 · 2s"));
    /// ```
    #[must_use]
    pub fn rendered(&self) -> String {
        let mut rendered = self.summary();
        for line in &self.excerpt {
            rendered.push('\n');
            rendered.push_str(line);
        }
        rendered
    }

    /// Formats the one-line summary header for this command result.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut segments = vec![match self.outcome {
            CommandOutcome::Succeeded => String::from("succeeded"),
            CommandOutcome::Failed => String::from("failed"),
            CommandOutcome::TimedOut => String::from("timed out"),
            CommandOutcome::Signalled => String::from("terminated by signal"),
        }];
        if self.outcome == CommandOutcome::Failed
            && let Some(exit_code) = self.exit_code
        {
            segments.push(format!("exit {exit_code}"));
        }
        segments.push(format_duration(self.duration_millis));
        if self.captured_lines != 0 {
            let noun = if self.captured_lines == 1 {
                "line"
            } else {
                "lines"
            };
            segments.push(format!("{} {noun} captured", self.captured_lines));
        }
        if self.capture_truncated {
            segments.push(String::from("capture truncated"));
        }
        segments.join(" · ")
    }
}

/// Names the action an agent is about to take, for transcript rendering.
///
/// Shell commands are recorded separately as [`RecordedOutput::ShellCommand`]
/// because they carry their own live output.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionSummary {
    /// Reads one workspace file.
    Read {
        /// Stores the display path of the file.
        path: String,
    },
    /// Creates or overwrites one workspace file.
    Write {
        /// Stores the display path of the file.
        path: String,
    },
    /// Edits one workspace file in place.
    Edit {
        /// Stores the display path of the file.
        path: String,
    },
    /// Finds files matching a glob.
    Glob {
        /// Stores the glob expression.
        pattern: String,
    },
    /// Searches workspace contents.
    Search {
        /// Stores the search expression.
        pattern: String,
    },
    /// Invokes an extension capability.
    Capability {
        /// Stores the stable tool identity.
        tool: String,
    },
}

impl ActionSummary {
    /// Describes the action while it runs.
    #[must_use]
    pub fn started(&self) -> String {
        match self {
            Self::Read { path } => format!("reading {path}"),
            Self::Write { path } => format!("writing {path}"),
            Self::Edit { path } => format!("editing {path}"),
            Self::Glob { pattern } => format!("finding files matching {pattern}"),
            Self::Search { pattern } => format!("searching for {pattern}"),
            Self::Capability { tool } => format!("using capability {tool}"),
        }
    }

    /// Describes the action after it completed.
    #[must_use]
    pub fn completed(&self) -> String {
        match self {
            Self::Read { path } => format!("read {path}"),
            Self::Write { path } => format!("wrote {path}"),
            Self::Edit { path } => format!("edited {path}"),
            Self::Glob { pattern } => format!("found files matching {pattern}"),
            Self::Search { pattern } => format!("searched for {pattern}"),
            Self::Capability { tool } => format!("used capability {tool}"),
        }
    }
}

/// Represents durable output stored in a session transcript.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RecordedOutput {
    /// Stores a complete assistant message.
    AssistantText(String),
    /// Stores a streamed fragment of an assistant message.
    AssistantDelta(String),
    /// Stores a displayed shell command.
    ShellCommand(String),
    /// Stores the action the agent started.
    ActionStarted(ActionSummary),
    /// Stores one compact completed-command outcome.
    CommandResult(CommandResult),
    /// Stores a compact file-edit notification.
    FileEdited(PathBuf),
    /// Stores a low-emphasis runtime status.
    Status(String),
    /// Stores a host notice.
    Notice(String),
    /// Stores a distinguishable error.
    Error(String),
}

/// Formats a millisecond duration into a compact human-readable label.
#[must_use]
pub fn format_duration(duration_millis: u64) -> String {
    if duration_millis < 1_000 {
        return format!("{duration_millis}ms");
    }
    let seconds = duration_millis / 1_000;
    let tenths = duration_millis % 1_000 / 100;
    if tenths == 0 {
        format!("{seconds}s")
    } else {
        format!("{seconds}.{tenths}s")
    }
}

/// Result of one shell command the agent or the person ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandFinished {
    /// Command that ran.
    pub command: String,
    /// Exact terminal state established for the process.
    pub termination: CommandTermination,
    /// Wall-clock execution time.
    pub duration_millis: u64,
    /// Bounded standard output.
    pub stdout: String,
    /// Whether standard output exceeded its capture bound.
    pub stdout_truncated: bool,
    /// Bounded standard error.
    pub stderr: String,
    /// Whether standard error exceeded its capture bound.
    pub stderr_truncated: bool,
}

/// Classifies how a command process terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandTermination {
    /// The process exited normally with this status code.
    Exited {
        /// Stores the platform exit status.
        code: i32,
    },
    /// The process terminated because of a signal when known by the platform.
    Signaled {
        /// Stores the Unix signal number when the platform exposes it.
        signal: Option<i32>,
    },
    /// The process was killed after its configured deadline.
    TimedOut,
}

/// Compacts a finished command into the one-line result a transcript shows.
///
/// # Examples
///
/// ```
/// use ansi_interpreter::{CommandFinished, CommandOutcome, CommandTermination, compact_command_result};
///
/// let command = CommandFinished {
///     command: "true".to_owned(),
///     termination: CommandTermination::Exited { code: 0 },
///     stdout: String::new(),
///     stderr: String::new(),
///     stdout_truncated: false,
///     stderr_truncated: false,
///     duration_millis: 3,
/// };
/// assert_eq!(compact_command_result(&command).outcome, CommandOutcome::Succeeded);
/// ```
#[must_use]
pub fn compact_command_result(command: &CommandFinished) -> CommandResult {
    let (outcome, exit_code) = match command.termination {
        CommandTermination::Exited { code: 0 } => (CommandOutcome::Succeeded, Some(0)),
        CommandTermination::Exited { code } => (CommandOutcome::Failed, Some(code)),
        CommandTermination::Signaled { signal: _signal } => (CommandOutcome::Signalled, None),
        CommandTermination::TimedOut => (CommandOutcome::TimedOut, None),
    };
    let stdout = command_output_lines(&command.stdout);
    let stderr = command_output_lines(&command.stderr);
    let captured_lines = stdout.len().saturating_add(stderr.len());
    let excerpt = if captured_lines <= 3 {
        let mut excerpt = stdout;
        excerpt.extend(stderr);
        excerpt
    } else {
        match outcome {
            CommandOutcome::Succeeded => {
                let line = match last_meaningful_line(&stdout) {
                    Some(line) => Some(line),
                    None => last_meaningful_line(&stderr),
                };
                match line {
                    Some(line) => vec![line],
                    None => Vec::new(),
                }
            }
            CommandOutcome::Failed | CommandOutcome::TimedOut | CommandOutcome::Signalled => {
                let source = if has_meaningful_line(&stderr) {
                    &stderr
                } else {
                    &stdout
                };
                trailing_meaningful_lines(source, 5)
            }
        }
    };
    CommandResult {
        outcome,
        exit_code,
        duration_millis: command.duration_millis,
        captured_lines,
        capture_truncated: command.stdout_truncated || command.stderr_truncated,
        excerpt,
    }
}

fn command_output_lines(output: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for line in output.lines() {
        lines.push(line.to_owned());
    }
    lines
}

fn has_meaningful_line(lines: &[String]) -> bool {
    for line in lines {
        if !line.trim().is_empty() {
            return true;
        }
    }
    false
}

fn last_meaningful_line(lines: &[String]) -> Option<String> {
    for line in lines.iter().rev() {
        if !line.trim().is_empty() {
            return Some(line.clone());
        }
    }
    None
}

fn trailing_meaningful_lines(lines: &[String], limit: usize) -> Vec<String> {
    let mut excerpt = Vec::new();
    for line in lines.iter().rev() {
        if line.trim().is_empty() {
            continue;
        }
        excerpt.push(line.clone());
        if excerpt.len() == limit {
            break;
        }
    }
    excerpt.reverse();
    excerpt
}
