//! The failures a session host reports back to a user interface.

use std::error::Error;
use std::fmt;

use crate::transcript::SessionError;

use super::HostError;
use super::TurnOutcome;

/// Reports a failed interpreter operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpreterError {
    /// Reports exhaustion of the configured model-step bound.
    StepLimit {
        /// Stores the configured maximum number of model calls.
        limit: usize,
    },
    /// Reports failure while creating, validating, or restoring a session.
    Session(SessionError),
    /// Reports failure while starting or waiting for a human shell process.
    UserShell {
        /// Stores the process-boundary diagnostic.
        message: String,
    },
}

impl fmt::Display for InterpreterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StepLimit { limit } => {
                let noun = if *limit == 1 { "step" } else { "steps" };
                write!(
                    formatter,
                    "model step limit reached after {limit} {noun} (--max-steps {limit})"
                )
            }
            Self::Session(error) => error.fmt(formatter),
            Self::UserShell { message } => formatter.write_str(message),
        }
    }
}

impl Error for InterpreterError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::StepLimit { limit: _limit } => None,
            Self::Session(error) => Some(error),
            Self::UserShell { message: _message } => None,
        }
    }
}

impl From<SessionError> for InterpreterError {
    fn from(error: SessionError) -> Self {
        Self::Session(error)
    }
}

impl From<HostError> for InterpreterError {
    fn from(error: HostError) -> Self {
        Self::UserShell {
            message: error.to_string(),
        }
    }
}

impl InterpreterError {
    /// Classifies the turn this error ended.
    ///
    /// A cancelled turn ends through its `TurnFinished` event, not an error,
    /// so every error is a failure.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::interpreter::{InterpreterError, TurnOutcome};
    ///
    /// let error = InterpreterError::StepLimit { limit: 1 };
    /// assert_eq!(error.turn_outcome(), TurnOutcome::Failed);
    /// ```
    #[must_use]
    pub const fn turn_outcome(&self) -> TurnOutcome {
        match self {
            Self::StepLimit { limit: _ } | Self::Session(_) | Self::UserShell { message: _ } => {
                TurnOutcome::Failed
            }
        }
    }
}
