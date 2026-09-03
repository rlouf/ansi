//! The words a transcript is made of: what a person submitted and what it produced.
//!
//! Persistence lives in the runtime's journal and user interfaces render the
//! entries; this module owns neither, only the vocabulary they share.

mod error;
pub(crate) mod output;

use std::fmt;

use serde::{Deserialize, Serialize};

pub use self::error::SessionError;

/// A shell request the person typed, run for them rather than the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserShellInvocation {
    /// Opens the configured shell as an interactive subprocess.
    Interactive,
    /// Runs one command through the configured shell.
    Command(String),
}

/// Distinguishes a shell the person watches from one whose output the model sees.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum ShellInput {
    /// Runs in the terminal; the output goes to the person only.
    Inherited(UserShellInvocation),
    /// Runs captured; the output is shown and enters the model's context.
    Captured(String),
}

impl fmt::Display for ShellInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inherited(UserShellInvocation::Interactive) => formatter.write_str("!"),
            Self::Inherited(UserShellInvocation::Command(command)) => {
                write!(formatter, "!{command}")
            }
            Self::Captured(command) => write!(formatter, "!!{command}"),
        }
    }
}
