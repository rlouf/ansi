//! Defines opaque capability contracts, invocations, and session lifecycles.

use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::world::World;

/// Classifies a recoverable opaque-capability failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpaqueErrorCode {
    /// The function or internal capability is unavailable.
    UnknownCapability,
    /// Arguments do not match the registered opaque contract.
    InvalidArguments,
    /// The capability failed for an implementation-specific reason.
    Io,
}

/// Stable model-independent identity of one executable capability.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CapabilityId(String);

impl CapabilityId {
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
pub struct CapabilityContract {
    id: CapabilityId,
    canonical_parameters: serde_json::Value,
}

impl CapabilityContract {
    /// Creates a canonical opaque capability contract.
    #[must_use]
    pub fn new(id: CapabilityId, canonical_parameters: serde_json::Value) -> Self {
        Self {
            id,
            canonical_parameters,
        }
    }

    /// Returns the internal capability identity.
    #[must_use]
    pub const fn id(&self) -> &CapabilityId {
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
pub struct OpaqueInvocation {
    tool: CapabilityId,
    arguments: serde_json::Value,
}

impl OpaqueInvocation {
    /// Creates a canonical invocation for one internal capability.
    #[must_use]
    pub fn new(tool: CapabilityId, arguments: serde_json::Value) -> Self {
        Self { tool, arguments }
    }

    /// Returns the internal capability identity.
    #[must_use]
    pub const fn tool(&self) -> &CapabilityId {
        &self.tool
    }

    /// Returns the canonical arguments.
    #[must_use]
    pub const fn arguments(&self) -> &serde_json::Value {
        &self.arguments
    }

    /// Splits this invocation into its identity and canonical arguments.
    #[must_use]
    pub fn into_parts(self) -> (CapabilityId, serde_json::Value) {
        (self.tool, self.arguments)
    }
}

/// One opaque result before model-specific rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpaqueOutcome {
    content: String,
    is_error: bool,
    error_code: Option<OpaqueErrorCode>,
}

impl OpaqueOutcome {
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
    pub fn error(code: OpaqueErrorCode, content: impl Into<String>) -> Self {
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
    pub const fn error_code(&self) -> Option<OpaqueErrorCode> {
        self.error_code
    }

    pub(crate) fn into_parts(self) -> (String, bool, Option<OpaqueErrorCode>) {
        (self.content, self.is_error, self.error_code)
    }
}

/// Immutable per-session authority supplied to capability providers.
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
    pub fn new(root: impl AsRef<Path>) -> Result<Self, CapabilitySetupError> {
        let workspace_root = fs::canonicalize(root).map_err(CapabilitySetupError::from)?;
        if !fs::metadata(&workspace_root)
            .map_err(CapabilitySetupError::from)?
            .is_dir()
        {
            return Err(CapabilitySetupError::new(
                "workspace root is not a directory",
            ));
        }
        Ok(Self { workspace_root })
    }

    /// Returns the canonical workspace root.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }
}

/// Reports failure while creating a workspace-bound capability executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySetupError {
    message: String,
}

impl CapabilitySetupError {
    /// Creates a bounded setup error message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CapabilitySetupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for CapabilitySetupError {}

impl From<std::io::Error> for CapabilitySetupError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

/// Executes canonical invocations for one provider during one session.
pub trait OpaqueExecutor {
    /// Executes one invocation whose identity belongs to this executor.
    fn execute(&mut self, invocation: OpaqueInvocation) -> OpaqueOutcome;
}

/// Describes internal capabilities and creates their session executor.
pub trait CapabilityProvider: Send + Sync {
    /// Returns the canonical contracts implemented by this provider.
    fn contracts(&self) -> Vec<CapabilityContract>;

    /// Creates mutable per-session execution state.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider cannot initialize for this session.
    fn start(
        &self,
        _context: &SessionContext,
    ) -> Result<Option<Box<dyn OpaqueExecutor>>, CapabilitySetupError> {
        Ok(None)
    }

    /// Creates the session's authoritative semantic world when this provider owns it.
    ///
    /// Ordinary opaque providers return no world.
    fn start_world(
        &self,
        _context: &SessionContext,
    ) -> Result<Option<Box<dyn World>>, CapabilitySetupError> {
        Ok(None)
    }
}

/// Describes one capability that can be registered without a grouped provider.
pub trait OpaqueFunction: Send + Sync {
    /// Returns this function's canonical internal contract.
    fn contract(&self) -> CapabilityContract;

    /// Creates mutable per-session function state.
    ///
    /// # Errors
    ///
    /// Returns an error when the function cannot initialize for this session.
    fn start(
        &self,
        context: &SessionContext,
    ) -> Result<Box<dyn OpaqueFunctionExecutor>, CapabilitySetupError>;
}

/// Executes canonical arguments for one function during one session.
pub trait OpaqueFunctionExecutor {
    /// Executes one canonical argument object.
    fn execute(&mut self, arguments: serde_json::Value) -> OpaqueOutcome;
}
