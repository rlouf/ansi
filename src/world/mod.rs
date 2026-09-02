//! Semantic boundary between ansi and one authoritative environment.

use std::error::Error;
use std::fmt;

use crate::capability::CancellationToken;
use crate::capability::{ProviderSetupError, SessionContext, ToolContract};
use crate::effect::RetryPolicy;
use crate::semantic::action::Action;
use crate::semantic::observation::{Observation, RejectionReason, WorkspaceObserved};

/// Filesystem-backed implementation used by the packaged ansi runtime.
pub mod filesystem;

/// Tool contracts and canonical argument shapes for the world's actions.
pub mod contracts;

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
    /// Returns the tool contracts whose actions this world executes.
    ///
    /// Lowering from model-visible calls to [`Action`] lives in
    /// [`crate::surface`]; the contracts only name the stable tool ids and
    /// argument shapes that lowering targets.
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
    /// The world re-validates structure, paths, and revisions itself and
    /// never trusts that the action was authorized by an
    /// [`ActionDomain`](crate::semantic::domain::ActionDomain): the domain
    /// guards generation against stale knowledge, while the world guards the
    /// workspace against everything that can reach it, including replayed
    /// journals and concurrent external edits. The duplication is deliberate
    /// defense in depth.
    ///
    /// Long-running actions such as shell commands poll `cancellation` and
    /// stop early, reporting a cancelled rejection, once it is set.
    ///
    /// # Errors
    ///
    /// Returns [`WorldError`] only when the world itself can no longer be
    /// trusted or observed: the sandbox root was lost or replaced, or the
    /// post-action refresh cannot be attempted at all. Every failure that is
    /// specific to the action, including invalid paths, stale revisions, and
    /// cancelled commands, is reported as [`Observation::ActionRejected`] so
    /// the model can recover from it.
    fn execute(
        &mut self,
        action: Action,
        cancellation: &CancellationToken,
    ) -> Result<WorldExecution, WorldError>;

    /// Returns the retry contract for an action, or `None` for pure observations.
    ///
    /// The world owns this judgment because only it knows which actions
    /// change external state and which revision checks make a repeat safe.
    fn retry_policy(&self, action: &Action) -> Option<RetryPolicy> {
        match action {
            Action::Write(_) | Action::Edit(_) => Some(RetryPolicy::ContentIdempotent),
            Action::Bash(_) => Some(RetryPolicy::Unsafe),
            Action::Read(_) | Action::Glob(_) | Action::Search(_) => None,
        }
    }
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
    reason: RejectionReason,
    message: String,
}

impl WorldError {
    /// Creates a bounded fatal world error classified by its rejection reason.
    #[must_use]
    pub fn new(reason: RejectionReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }

    /// Returns the stable classification of this failure.
    #[must_use]
    pub const fn reason(&self) -> RejectionReason {
        self.reason
    }

    /// Returns the bounded diagnostic.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for WorldError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for WorldError {}
