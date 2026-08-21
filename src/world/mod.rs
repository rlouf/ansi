//! Semantic boundary between ansi and one authoritative environment.

use std::error::Error;
use std::fmt;

use crate::semantic::action::Action;
use crate::semantic::observation::{Observation, WorkspaceObserved};

/// Filesystem-backed implementation used by the packaged ansi runtime.
pub mod filesystem;

/// Executes canonical actions and observes ambient state for one session.
pub trait World: Send {
    /// Invalidates cached ambient state after an uncontrolled external effect.
    fn invalidate(&mut self) {}

    /// Observes ambient workspace state without requiring a model action.
    fn observe(&mut self) -> Result<WorkspaceObserved, WorldError>;

    /// Executes exactly one typed canonical action.
    fn execute(&mut self, action: Action) -> Result<Observation, WorldError>;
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
