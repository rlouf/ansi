//! Errors returned while preparing or executing one invocation.

use std::fmt;

use crate::result::AgentRunResult;

pub use ansi_protocol::{AgentError, AgentErrorKind};
/// Carries a cooperative abort reason and the partial run result.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentRunAborted {
    /// Names why the run stopped.
    pub reason: crate::model::AbortReason,
    /// Preserves all proposals and traces produced before the abort.
    pub result: AgentRunResult,
}

/// Separates cooperative aborts from ordinary execution failures.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentRunError {
    /// Returns the partial result of a cooperative abort.
    Aborted(Box<AgentRunAborted>),
    /// Reports a failure that has no valid run result.
    Failed(AgentError),
}

impl fmt::Display for AgentRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentRunError::Aborted(aborted) => {
                write!(formatter, "agent run aborted: {}", aborted.reason)
            }
            AgentRunError::Failed(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for AgentRunError {}

impl From<AgentError> for AgentRunError {
    fn from(error: AgentError) -> Self {
        AgentRunError::Failed(error)
    }
}
