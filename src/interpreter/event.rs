use serde::{Deserialize, Serialize};

use crate::provider::conversation::ConversationMessage;
use crate::provider::model::ModelToolDefinition;
use crate::runtime::trajectory::ModelInvocation;
use crate::semantic::domain::ActionDomain;
use crate::semantic::observation::CommandFinished;
use crate::session::output::{CommandResult, RecordedOutput};
use crate::skill::{SkillCatalogSnapshot, SkillManifest};
use crate::surface::compiler::SchemaConstraintMode;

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

/// Describes the provider-neutral prefix prepared for the next model request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContextInspection {
    /// Stores the complete system prompt.
    pub system_prompt: String,
    /// Stores provider-neutral messages in request order.
    pub messages: Vec<ConversationMessage>,
    /// Stores exact model-visible tool definitions.
    pub tools: Vec<ModelToolDefinition>,
    /// Stores the knowledge-derived action domain.
    pub action_domain: ActionDomain,
    /// Stores the selected schema constraint mode.
    pub schema_mode: SchemaConstraintMode,
    /// Stores the approximate input-token count.
    pub estimated_input_tokens: usize,
}

/// Describes the process-local skill catalog and active manifests.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SkillInspection {
    /// Stores the complete discovered catalog snapshot.
    pub catalog: SkillCatalogSnapshot,
    /// Stores active manifests in activation order.
    pub active: Vec<SkillManifest>,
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
    /// Describes the prefix for the next model request.
    Context(Box<ContextInspection>),
    /// Describes the skill catalog and active manifests.
    Skills(Box<SkillInspection>),
    /// Preserves one exact dispatched model request.
    Request(Box<ModelInvocation>),
    /// Preserves two exact requests selected for comparison.
    RequestDiff {
        /// Stores the earlier request.
        before: Box<ModelInvocation>,
        /// Stores the later request.
        after: Box<ModelInvocation>,
    },
    /// Lists sessions visible in the current workspace.
    Sessions(Vec<InterpreterSessionSummary>),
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
            RecordedOutput::CommandOutput(output) => Self::CommandOutput(output),
            RecordedOutput::CommandResult(result) => Self::CommandResult(result),
            RecordedOutput::FileEdited(path) => Self::FileEdited(path),
            RecordedOutput::Status(status) => Self::Status(status),
            RecordedOutput::Notice(notice) => Self::Notice(notice),
            RecordedOutput::Error(error) => Self::Error(error),
        }
    }
}
