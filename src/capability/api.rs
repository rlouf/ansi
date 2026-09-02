//! Defines tool contracts, extension invocations, outcomes, and session lifecycles.

use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::environment::ExecutionEnvironment;

/// Classifies a recoverable capability failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityErrorCode {
    /// The function or internal capability is unavailable.
    UnknownCapability,
    /// Arguments do not match the registered tool contract.
    InvalidArguments,
    /// The capability failed for an implementation-specific reason.
    Io,
}

/// Stores the stable model-independent identity of one model-callable tool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolId(String);

impl ToolId {
    /// Creates a stable internal identity.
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

/// Describes the identity and canonical arguments of one model-callable tool.
///
/// # Examples
///
/// ```
/// use ansi::capability::{ToolId, ToolContract};
///
/// let contract = ToolContract::new(
///     ToolId::new("project.lookup"),
///     serde_json::json!({"type": "object"}),
/// );
/// assert_eq!(contract.id().as_str(), "project.lookup");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolContract {
    id: ToolId,
    canonical_parameters: serde_json::Value,
}

impl ToolContract {
    /// Creates a model-independent tool contract.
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

/// Stores one canonical tool invocation produced through a validated presentation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInvocation {
    tool_id: ToolId,
    arguments: serde_json::Value,
}

impl ToolInvocation {
    /// Creates a canonical invocation for one internal tool.
    #[must_use]
    pub fn new(tool_id: ToolId, arguments: serde_json::Value) -> Self {
        Self { tool_id, arguments }
    }

    /// Returns the internal tool identity.
    #[must_use]
    pub const fn tool_id(&self) -> &ToolId {
        &self.tool_id
    }

    /// Returns the canonical arguments.
    #[must_use]
    pub const fn arguments(&self) -> &serde_json::Value {
        &self.arguments
    }

    /// Splits this invocation into its identity and canonical arguments.
    #[must_use]
    pub fn into_parts(self) -> (ToolId, serde_json::Value) {
        (self.tool_id, self.arguments)
    }
}

/// Stores one capability result before model-specific rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityOutcome {
    content: String,
    is_error: bool,
    error_code: Option<CapabilityErrorCode>,
}

impl CapabilityOutcome {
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
    pub fn error(code: CapabilityErrorCode, content: impl Into<String>) -> Self {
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
    pub const fn error_code(&self) -> Option<CapabilityErrorCode> {
        self.error_code
    }

    pub(crate) fn into_parts(self) -> (String, bool, Option<CapabilityErrorCode>) {
        (self.content, self.is_error, self.error_code)
    }
}

/// A shareable cooperative cancellation signal shared by model calls and world actions.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    /// Creates an unset cancellation token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps an existing atomic cancellation flag.
    #[must_use]
    pub fn from_flag(cancelled: Arc<AtomicBool>) -> Self {
        Self { cancelled }
    }

    /// Requests cancellation for every clone of this token.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Returns whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Immutable per-session authority supplied to capability and world providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionContext {
    workspace_root: PathBuf,
    execution_environment: Option<ExecutionEnvironment>,
}

impl SessionContext {
    /// Opens and canonicalizes one workspace directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the path is missing, inaccessible, or not a directory.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, ProviderSetupError> {
        Self::new_with_environment_discovery(root, true)
    }

    pub(crate) fn new_with_environment_discovery(
        root: impl AsRef<Path>,
        enabled: bool,
    ) -> Result<Self, ProviderSetupError> {
        let root = root.as_ref();
        let workspace_root = fs::canonicalize(root).map_err(|error| {
            ProviderSetupError::new(format!("workspace {} is unusable: {error}", root.display()))
        })?;
        if !fs::metadata(&workspace_root)
            .map_err(ProviderSetupError::from)?
            .is_dir()
        {
            return Err(ProviderSetupError::new("workspace root is not a directory"));
        }
        let execution_environment =
            enabled.then(|| ExecutionEnvironment::discover(&workspace_root));
        Ok(Self {
            workspace_root,
            execution_environment,
        })
    }

    /// Returns the canonical workspace root.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns platform and CLI capabilities discovered for this session.
    #[must_use]
    pub const fn execution_environment(&self) -> Option<&ExecutionEnvironment> {
        self.execution_environment.as_ref()
    }
}

/// Reports failure while creating a workspace-bound provider session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSetupError {
    message: String,
}

impl ProviderSetupError {
    /// Creates a bounded setup error message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ProviderSetupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ProviderSetupError {}

impl From<std::io::Error> for ProviderSetupError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

/// Executes canonical invocations for one provider during one session.
pub trait CapabilityExecutor: Send {
    /// Executes one invocation whose identity belongs to this executor.
    fn execute(&mut self, invocation: ToolInvocation) -> CapabilityOutcome;
}

/// Describes directly executed capabilities and creates their session executor.
pub trait CapabilityProvider: Send + Sync {
    /// Returns the tool contracts implemented by this provider.
    fn contracts(&self) -> Vec<ToolContract>;

    /// Creates mutable per-session execution state.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider cannot initialize for this session.
    fn start(
        &self,
        context: &SessionContext,
    ) -> Result<Box<dyn CapabilityExecutor>, ProviderSetupError>;
}

/// Describes and executes one independently registered capability.
pub trait Capability: Send + Sync {
    /// Returns this capability's model-independent tool contract.
    fn contract(&self) -> ToolContract;

    /// Executes one canonical argument object in a workspace session.
    fn execute(&self, context: &SessionContext, arguments: serde_json::Value) -> CapabilityOutcome;
}
