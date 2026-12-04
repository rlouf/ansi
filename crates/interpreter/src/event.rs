//! Defines the events and inspection payloads the interpreter emits.

use serde::{Deserialize, Serialize};

use std::path::PathBuf;

use serde_json::Value;

use super::output::{ActionSummary, CommandFinished, CommandResult, RecordedOutput};

/// Summarizes one submitted turn for history navigation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TurnSummary {
    /// Stores the one-based turn number.
    pub turn: u64,
    /// Stores the user-facing submitted input.
    pub input: String,
}

/// Preserves one turn and its complete durable output for inspection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TurnInspection {
    /// Stores the one-based turn number.
    pub turn: u64,
    /// Stores the user-facing submitted input.
    pub input: String,
    /// Stores durable output in emission order.
    pub output: Vec<RecordedOutput>,
}

/// Preserves complete captured process output for one turn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommandOutputInspection {
    /// Stores the inspected one-based turn number.
    pub turn: u64,
    /// Stores captured commands in execution order.
    pub commands: Vec<CommandFinished>,
}

/// Describes one discovered skill.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SkillSummary {
    /// Stores the skill's name as the model refers to it.
    pub name: String,
    /// Stores the authored one-line description.
    pub description: String,
    /// Stores where the skill was discovered.
    pub path: PathBuf,
    /// Says where the skill came from: the workspace, the user, or an explicit root.
    pub scope: String,
}

/// Describes the skills a session can use and the ones it has activated.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SkillInspection {
    /// Stores every discovered skill in catalog order.
    pub available: Vec<SkillSummary>,
    /// Stores catalog diagnostics such as shadowed or invalid skills.
    pub diagnostics: Vec<String>,
}

/// Describes the prefix the next model request will carry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContextPreview {
    /// Stores the system prompt as the model receives it.
    pub system_prompt: String,
    /// Stores the conversation messages in provider order.
    pub messages: Vec<Value>,
    /// Stores the tool definitions the request will carry.
    pub tools: Vec<Value>,
    /// Stores a rough input token estimate.
    pub estimated_input_tokens: usize,
}

/// Preserves one model request as it was dispatched.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RequestInspection {
    /// Stores the turn the request belongs to.
    pub turn: u64,
    /// Stores the request's position within the turn, starting at one.
    pub index: usize,
    /// Names the provider or API the request went to.
    pub provider: String,
    /// Names the model the request selected.
    pub model: String,
    /// Stores the system prompt as sent.
    pub system_prompt: String,
    /// Stores the conversation messages as sent.
    pub messages: Vec<Value>,
    /// Stores the tool definitions as sent.
    pub tools: Vec<Value>,
    /// Stores the exact provider payload when it is retained.
    pub payload: Value,
    /// Stores the content address of the exact payload.
    pub payload_address: String,
}

/// Summarizes one session for interactive selection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InterpreterSessionSummary {
    /// Stores the durable session identifier.
    pub id: String,
    /// Stores the optional human-assigned name.
    pub name: Option<String>,
    /// Stores the optional first-turn preview.
    pub preview: Option<String>,
    /// Reports whether this session is active.
    pub current: bool,
}

/// Represents structured inspection data emitted by the interpreter.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum InterpreterInspection {
    /// Lists submitted turns in active-branch order.
    History(Vec<TurnSummary>),
    /// Preserves one selected turn and its durable output.
    Turn(Box<TurnInspection>),
    /// Preserves full captured command output for one selected turn.
    CommandOutput(Box<CommandOutputInspection>),
    /// Describes the skill catalog and active manifests.
    Skills(Box<SkillInspection>),
    /// Preserves one exact dispatched model request.
    Request(Box<RequestInspection>),
}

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

/// Says how one numbered turn ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    /// The interpreter finished the request.
    Succeeded,
    /// The interpreter returned an error.
    Failed,
    /// An unmet prerequisite prevented the request from completing.
    Blocked,
    /// The user cancelled the request.
    Cancelled,
}

/// Token usage and context occupancy recorded for one completed turn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TurnUsage {
    /// Input/prompt tokens reported for the turn.
    pub input_tokens: u64,
    /// Output/completion tokens reported for the turn.
    pub output_tokens: u64,
    /// Total tokens reported for the turn.
    pub total_tokens: u64,
    /// Cached input tokens reported for the turn, when available.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cached_tokens: u64,
    /// Model context window capacity in tokens, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
}

const fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Counts subagents throughout the current turn’s descendant tree.
///
/// # Examples
///
/// ```
/// let activity = ansi_interpreter::SubagentActivity {
///     running: 2,
///     completed: 1,
///     ..Default::default()
/// };
/// assert_eq!(activity.running + activity.completed, 3);
/// ```
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubagentActivity {
    /// Counts descendants with a claimed turn.
    pub running: usize,
    /// Counts descendants awaiting execution or retry.
    pub queued: usize,
    /// Counts successfully completed descendants.
    pub completed: usize,
    /// Counts descendants whose turn failed.
    pub failed: usize,
    /// Counts cancelled descendants.
    pub cancelled: usize,
}

/// Represents structured output emitted by the interpreter.
///
/// Durable variants mirror [`RecordedOutput`] and enter the transcript. The
/// turn and action boundaries are transient, like activity updates: they let
/// a consumer reconstruct a run without changing what is stored.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum InterpreterEvent {
    /// Opens one numbered submission with the text the user sent.
    TurnStarted {
        /// Stores the one-based turn number.
        turn: u64,
        /// Stores the user-facing submitted input.
        input: String,
    },
    /// Renders a complete assistant message.
    AssistantText(String),
    /// Appends a streamed fragment of an assistant message.
    AssistantDelta(String),
    /// Appends a streamed fragment of the model's internal reasoning.
    ReasoningDelta(String),
    /// Renders a shell command without executing it.
    ShellCommand(String),
    /// Renders the action the agent started.
    ActionStarted(ActionSummary),
    /// Reports that the last started non-shell action observed its result.
    ///
    /// A rejected or failed action reports [`InterpreterEvent::Error`]
    /// instead, and a shell command reports [`InterpreterEvent::CommandResult`].
    ActionFinished(ActionSummary),
    /// Renders one compact completed-command outcome.
    CommandResult(CommandResult),
    /// Updates transient model or action activity without entering history.
    Activity(InterpreterActivity),
    /// Updates the current turn's direct subagent counts.
    Subagents(SubagentActivity),
    /// Clears one transient activity and exposes its final timing to monitors.
    ActivityFinished(InterpreterActivity),
    /// Reports provider token usage and context window metrics for the turn.
    TurnUsage(TurnUsage),
    /// Closes one numbered submission with its outcome and cost.
    TurnFinished {
        /// Stores the one-based turn number.
        turn: u64,
        /// Says how the turn ended.
        outcome: TurnOutcome,
        /// Counts the model/tool steps the turn used.
        steps: usize,
        /// Stores wall-clock time from submission to completion.
        elapsed_millis: u64,
    },
    /// Renders a compact file-edit notification.
    FileEdited(std::path::PathBuf),
    /// Renders a low-emphasis runtime status.
    Status(String),
    /// Carries structured history, session, or request inspection data.
    Inspection(InterpreterInspection),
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
            RecordedOutput::ActionStarted(summary) => Self::ActionStarted(summary),
            RecordedOutput::CommandResult(result) => Self::CommandResult(result),
            RecordedOutput::FileEdited(path) => Self::FileEdited(path),
            RecordedOutput::Status(status) => Self::Status(status),
            RecordedOutput::Notice(notice) => Self::Notice(notice),
            RecordedOutput::Error(error) => Self::Error(error),
        }
    }
}
