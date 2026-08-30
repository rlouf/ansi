//! Semantic boundary between ansi and one authoritative environment.

use std::error::Error;
use std::fmt;

use crate::capability::{ProviderSetupError, SessionContext, ToolContract};
use crate::provider::model::CancellationToken;
use crate::semantic::action::Action;
use crate::semantic::observation::{Observation, WorkspaceObserved};

/// Filesystem-backed implementation used by the packaged ansi runtime.
pub mod filesystem;

/// Describes world-backed tool contracts and creates their semantic world.
///
/// # Examples
///
/// ```
/// use ansi::world::WorldProvider;
/// use ansi::world::filesystem::FilesystemProvider;
///
/// let contracts = WorldProvider::contracts(&FilesystemProvider);
/// assert!(contracts.iter().any(|contract| contract.id().as_str() == "fs.read"));
/// ```
pub trait WorldProvider: Send + Sync {
    /// Returns the tool contracts that lower to actions in this world.
    fn contracts(&self) -> Vec<ToolContract>;

    /// Creates the authoritative semantic world for one workspace session.
    ///
    /// # Errors
    ///
    /// Returns an error when the world cannot initialize for this session.
    fn start(&self, context: &SessionContext) -> Result<Box<dyn World>, ProviderSetupError>;
}

/// Executes canonical actions and observes ambient state for one session.
pub trait World: Send {
    /// Invalidates cached ambient state after an uncontrolled external effect.
    fn invalidate(&mut self) {}

    /// Observes ambient workspace state without requiring a model action.
    fn observe(&mut self) -> Result<WorkspaceObserved, WorldError>;

    /// Executes exactly one typed canonical action.
    ///
    /// Long-running actions such as shell commands poll `cancellation` and
    /// stop early, reporting a cancelled rejection, once it is set.
    fn execute(
        &mut self,
        action: Action,
        cancellation: &CancellationToken,
    ) -> Result<WorldExecution, WorldError>;
}

/// Reports a known primary action outcome and its post-action refresh status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldExecution {
    /// Stores the typed terminal outcome of the action.
    pub primary: Observation,
    /// Distinguishes unnecessary refreshes from observed and failed refreshes.
    pub refresh: WorkspaceRefresh,
}

/// Reports whether authoritative ambient state was required and obtained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceRefresh {
    /// The primary operation cannot have changed ambient workspace state.
    NotRequired,
    /// The world observed authoritative ambient state after the primary outcome.
    Observed(WorkspaceObserved),
    /// The primary outcome is known but authoritative refresh was unavailable.
    Failed(WorldError),
}

/// Fatal inability to observe or interact with the world at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldError {
    message: String,
}

impl WorldError {
    /// Creates a bounded fatal world error.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for WorldError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for WorldError {}
