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
    /// use ansi::interpreter::{CommandOutcome, CommandResult};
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

    pub(crate) fn summary(&self) -> String {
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

pub(crate) fn format_duration(duration_millis: u64) -> String {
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
