//! Defines model-independent tool contracts, invocations, and session lifecycles.

use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::observation::Observation;
use crate::world::World;

/// Classifies a recoverable tool failure with a stable model-facing code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorCode {
    /// The function or internal identity is unavailable.
    UnknownTool,
    /// Arguments do not match the selected presentation or canonical contract.
    InvalidArguments,
    /// A path is empty, escapes the root, or traverses a symbolic link.
    InvalidPath,
    /// The requested path does not exist.
    NotFound,
    /// A file operation targeted something other than an ordinary file.
    NotAFile,
    /// A directory operation targeted something other than a directory.
    NotADirectory,
    /// The operating system denied the requested operation.
    PermissionDenied,
    /// A text tool encountered content that is not UTF-8.
    InvalidUtf8,
    /// A glob expression is invalid.
    InvalidGlob,
    /// A regular expression is invalid.
    InvalidRegex,
    /// An existing file must be read before it may be overwritten.
    MustReadBeforeWrite,
    /// A file must be read before it may be edited.
    MustReadBeforeEdit,
    /// A file changed after the read that authorized a mutation.
    StaleRevision,
    /// An edit target string was not found.
    EditTargetNotFound,
    /// A single edit target matched more than one span.
    AmbiguousEditTarget,
    /// A requested mutation would not change the file.
    NoChange,
    /// Model input or tool content exceeded a configured bound.
    InputTooLarge,
    /// A filesystem or tool operation failed for another reason.
    Io,
    /// A process could not be started.
    SpawnFailed,
    /// A process exceeded its deadline and was terminated.
    Timeout,
    /// One assistant turn requested more calls than the execution safety bound.
    CallLimit,
}

impl ToolErrorCode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownTool => "unknown_tool",
            Self::InvalidArguments => "invalid_arguments",
            Self::InvalidPath => "invalid_path",
            Self::NotFound => "not_found",
            Self::NotAFile => "not_a_file",
            Self::NotADirectory => "not_a_directory",
            Self::PermissionDenied => "permission_denied",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::InvalidGlob => "invalid_glob",
            Self::InvalidRegex => "invalid_regex",
            Self::MustReadBeforeWrite => "must_read_before_write",
            Self::MustReadBeforeEdit => "must_read_before_edit",
            Self::StaleRevision => "stale_revision",
            Self::EditTargetNotFound => "edit_target_not_found",
            Self::AmbiguousEditTarget => "ambiguous_edit_target",
            Self::NoChange => "no_change",
            Self::InputTooLarge => "input_too_large",
            Self::Io => "io",
            Self::SpawnFailed => "spawn_failed",
            Self::Timeout => "timeout",
            Self::CallLimit => "call_limit",
        }
    }
}

/// Stable model-independent identity of one executable capability.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolId(String);

impl ToolId {
    /// Creates an opaque internal identity.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the stable internal identity.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Describes the canonical argument contract of one internal capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolContract {
    id: ToolId,
    canonical_parameters: serde_json::Value,
}

impl ToolContract {
    /// Creates a canonical internal tool contract.
    #[must_use]
    pub fn new(id: ToolId, canonical_parameters: serde_json::Value) -> Self {
        Self {
            id,
            canonical_parameters,
        }
    }

    /// Returns the internal tool identity.
    #[must_use]
    pub const fn id(&self) -> &ToolId {
        &self.id
    }

    /// Returns the canonical JSON Schema for internal arguments.
    #[must_use]
    pub const fn canonical_parameters(&self) -> &serde_json::Value {
        &self.canonical_parameters
    }
}

/// One canonical invocation produced only through a validated presentation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocation {
    tool: ToolId,
    arguments: serde_json::Value,
}

impl ToolInvocation {
    /// Creates a canonical invocation for one internal capability.
    #[must_use]
    pub fn new(tool: ToolId, arguments: serde_json::Value) -> Self {
        Self { tool, arguments }
    }

    /// Returns the internal tool identity.
    #[must_use]
    pub const fn tool(&self) -> &ToolId {
        &self.tool
    }

    /// Returns the canonical arguments.
    #[must_use]
    pub const fn arguments(&self) -> &serde_json::Value {
        &self.arguments
    }

    /// Splits this invocation into its identity and canonical arguments.
    #[must_use]
    pub fn into_parts(self) -> (ToolId, serde_json::Value) {
        (self.tool, self.arguments)
    }
}

/// One internal tool result before model-specific result rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutcome {
    content: String,
    is_error: bool,
    error_code: Option<ToolErrorCode>,
}

/// Semantic observations plus the separate text/error payload rendered to a model.
///
/// Built-in capabilities populate `observations`. Opaque custom functions may
/// return only an outcome until they explicitly participate in knowledge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    outcome: ToolOutcome,
    observations: Vec<Observation>,
}

impl ToolResult {
    /// Creates a result that affects only the model transcript.
    #[must_use]
    pub fn opaque(outcome: ToolOutcome) -> Self {
        Self {
            outcome,
            observations: Vec::new(),
        }
    }

    /// Creates a result carrying authoritative typed observations.
    #[must_use]
    pub fn observed(outcome: ToolOutcome, observations: Vec<Observation>) -> Self {
        Self {
            outcome,
            observations,
        }
    }

    /// Returns typed observations without consuming the model-facing outcome.
    #[must_use]
    pub fn observations(&self) -> &[Observation] {
        &self.observations
    }

    /// Splits semantic observations from the presentation payload.
    #[must_use]
    pub fn into_parts(self) -> (ToolOutcome, Vec<Observation>) {
        (self.outcome, self.observations)
    }

    /// Consumes the result and returns its presentation payload.
    #[must_use]
    pub fn into_outcome(self) -> ToolOutcome {
        self.outcome
    }
}

impl ToolOutcome {
    /// Creates a successful internal result.
    #[must_use]
    pub fn success(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            error_code: None,
        }
    }

    /// Creates a failed internal result.
    #[must_use]
    pub fn error(code: ToolErrorCode, content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            error_code: Some(code),
        }
    }

    /// Returns the internal result content.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Returns whether execution failed.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        self.is_error
    }

    /// Returns the stable error category when execution failed.
    #[must_use]
    pub const fn error_code(&self) -> Option<ToolErrorCode> {
        self.error_code
    }

    pub(crate) fn into_parts(self) -> (String, bool, Option<ToolErrorCode>) {
        (self.content, self.is_error, self.error_code)
    }
}

/// Immutable per-session authority supplied to tool providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionContext {
    workspace_root: PathBuf,
}

impl SessionContext {
    /// Opens and canonicalizes one workspace directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the path is missing, inaccessible, or not a directory.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, ToolSetupError> {
        let workspace_root = fs::canonicalize(root).map_err(ToolSetupError::from)?;
        if !fs::metadata(&workspace_root)
            .map_err(ToolSetupError::from)?
            .is_dir()
        {
            return Err(ToolSetupError::new("workspace root is not a directory"));
        }
        Ok(Self { workspace_root })
    }

    /// Returns the canonical workspace root.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }
}

/// Reports failure while creating a workspace-bound tool executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSetupError {
    message: String,
}

impl ToolSetupError {
    /// Creates a bounded setup error message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ToolSetupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ToolSetupError {}

impl From<std::io::Error> for ToolSetupError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

/// Executes canonical invocations for one provider during one session.
pub trait ToolExecutor {
    /// Observes ambient state contributed by this executor before a model turn.
    ///
    /// Custom executors are non-observing unless they override this method.
    fn observe(&mut self) -> Result<Vec<Observation>, ToolOutcome> {
        Ok(Vec::new())
    }

    /// Executes one invocation whose identity belongs to this executor.
    fn execute(&mut self, invocation: ToolInvocation) -> ToolResult;
}

/// Describes internal capabilities and creates their session executor.
pub trait ToolProvider: Send + Sync {
    /// Returns the canonical contracts implemented by this provider.
    fn contracts(&self) -> Vec<ToolContract>;

    /// Creates mutable per-session execution state.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider cannot initialize for this session.
    fn start(&self, context: &SessionContext) -> Result<Box<dyn ToolExecutor>, ToolSetupError>;

    /// Creates the session's authoritative semantic world when this provider owns it.
    ///
    /// Ordinary opaque providers return no world.
    fn start_world(
        &self,
        _context: &SessionContext,
    ) -> Result<Option<Box<dyn World>>, ToolSetupError> {
        Ok(None)
    }
}

/// Describes one capability that can be registered without a grouped provider.
pub trait Function: Send + Sync {
    /// Returns this function's canonical internal contract.
    fn contract(&self) -> ToolContract;

    /// Creates mutable per-session function state.
    ///
    /// # Errors
    ///
    /// Returns an error when the function cannot initialize for this session.
    fn start(&self, context: &SessionContext) -> Result<Box<dyn FunctionExecutor>, ToolSetupError>;
}

/// Executes canonical arguments for one function during one session.
pub trait FunctionExecutor {
    /// Executes one canonical argument object.
    fn execute(&mut self, arguments: serde_json::Value) -> ToolOutcome;
}
