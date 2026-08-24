use serde::{Deserialize, Serialize};

use crate::session::output::{CommandResult, RecordedOutput};

/// Identifies a transient operation occupying the interpreter.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ActivityKind {
    /// Indicates a provider request awaiting a model response.
    Thinking {
        /// Identifies the provider attempt within the current model turn.
        attempt: usize,
    },
    /// Indicates a canonical action or custom capability currently executing.
    Running,
}

/// Reports elapsed time for one transient interpreter operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InterpreterActivity {
    /// Identifies the current interpreter phase.
    pub kind: ActivityKind,
    /// Stores elapsed wall-clock time in milliseconds.
    pub elapsed_millis: u64,
}

/// Represents structured output emitted by the interpreter.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum InterpreterEvent {
    /// Renders a complete assistant message.
    AssistantText(String),
    /// Appends a streamed fragment of an assistant message.
    AssistantDelta(String),
    /// Renders a shell command without executing it.
    ShellCommand(String),
    /// Renders output produced by the most recent command.
    CommandOutput(String),
    /// Renders one compact completed-command outcome.
    CommandResult(CommandResult),
    /// Updates transient model or action activity without entering history.
    Activity(InterpreterActivity),
    /// Clears one transient activity and exposes its final timing to monitors.
    ActivityFinished(InterpreterActivity),
    /// Renders a compact file-edit notification.
    FileEdited(std::path::PathBuf),
    /// Renders a low-emphasis runtime status.
    Status(String),
    /// Renders a host notice.
    Notice(String),
    /// Renders a distinguishable error.
    Error(String),
}

impl From<RecordedOutput> for InterpreterEvent {
    fn from(output: RecordedOutput) -> Self {
        match output {
            RecordedOutput::AssistantText(text) => Self::AssistantText(text),
            RecordedOutput::AssistantDelta(text) => Self::AssistantDelta(text),
            RecordedOutput::ShellCommand(command) => Self::ShellCommand(command),
            RecordedOutput::CommandOutput(output) => Self::CommandOutput(output),
            RecordedOutput::CommandResult(result) => Self::CommandResult(result),
            RecordedOutput::FileEdited(path) => Self::FileEdited(path),
            RecordedOutput::Status(status) => Self::Status(status),
            RecordedOutput::Notice(notice) => Self::Notice(notice),
            RecordedOutput::Error(error) => Self::Error(error),
        }
    }
}
