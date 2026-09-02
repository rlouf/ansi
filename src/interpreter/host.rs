//! Defines the process and paging capabilities a user interface lends the interpreter.

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::runtime::agent::UserShellInvocation;

use super::InterpreterInspection;

/// Describes the completion of a process attached to a user interface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostProcessStatus {
    success: bool,
    exit_code: Option<i32>,
}

impl HostProcessStatus {
    /// Creates a process status from its success flag and optional exit code.
    #[must_use]
    pub const fn new(success: bool, exit_code: Option<i32>) -> Self {
        Self { success, exit_code }
    }

    pub(crate) fn failure_message(self, process: &str) -> Option<String> {
        if self.success {
            return None;
        }
        match self.exit_code {
            Some(code) => Some(format!("{process} exited with status {code}")),
            None => Some(format!("{process} terminated by signal")),
        }
    }

    pub(crate) const fn exit_code(self) -> Option<i32> {
        self.exit_code
    }
}

/// Reports a failure at the user-interface process boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostError {
    message: String,
}

impl HostError {
    /// Creates a host error with a human-readable diagnostic.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for HostError {}

/// Supplies process and paging capabilities owned by a user interface.
pub trait InterpreterHost {
    /// Returns the shell executable displayed for an interactive invocation.
    fn shell_program(&self) -> PathBuf;

    /// Runs a shell with its standard streams attached to the user interface.
    ///
    /// # Errors
    ///
    /// Returns a host error when the interface cannot attach or run the shell.
    fn run_shell(
        &mut self,
        invocation: &UserShellInvocation,
        workspace_root: &Path,
    ) -> Result<HostProcessStatus, HostError>;

    /// Reports whether the host wants to show the diff using an attached process.
    fn can_show_workspace_diff(&self) -> bool;

    /// Shows the workspace diff using an attached process.
    ///
    /// # Errors
    ///
    /// Returns a host error when an attached diff was selected but could not run.
    fn show_workspace_diff(
        &mut self,
        workspace_root: &Path,
    ) -> Result<HostProcessStatus, HostError>;

    /// Presents structured inspection data outside the event stream when supported.
    ///
    /// Returning `false` asks the interpreter to emit the inspection as an event.
    ///
    /// # Errors
    ///
    /// Returns a host error when presentation was selected but failed.
    fn present_inspection(&mut self, inspection: &InterpreterInspection)
    -> Result<bool, HostError>;
}

/// Refuses every terminal attachment, for interpreters that run without a user.
///
/// [`Interpreter::new`] installs this host, so headless use needs no host at
/// all: `!` shells and attached diffs are refused with an explanatory error,
/// `/diff` falls back to a captured `git diff`, and inspections are emitted as
/// events.
///
/// # Examples
///
/// ```
/// use std::path::Path;
///
/// use ansi::interpreter::{DetachedHost, InterpreterHost};
///
/// let mut host = DetachedHost;
/// assert!(!host.can_show_workspace_diff());
/// assert!(host.show_workspace_diff(Path::new(".")).is_err());
/// ```
///
/// [`Interpreter::new`]: super::Interpreter::new
#[derive(Clone, Copy, Debug, Default)]
pub struct DetachedHost;

impl InterpreterHost for DetachedHost {
    fn shell_program(&self) -> PathBuf {
        PathBuf::from("/bin/sh")
    }

    fn run_shell(
        &mut self,
        _invocation: &UserShellInvocation,
        _workspace_root: &Path,
    ) -> Result<HostProcessStatus, HostError> {
        Err(HostError::new(
            "`!` requires an interactive terminal; use `!!command` to capture output",
        ))
    }

    fn can_show_workspace_diff(&self) -> bool {
        false
    }

    fn show_workspace_diff(
        &mut self,
        _workspace_root: &Path,
    ) -> Result<HostProcessStatus, HostError> {
        Err(HostError::new("attached workspace diff is unavailable"))
    }

    fn present_inspection(
        &mut self,
        _inspection: &InterpreterInspection,
    ) -> Result<bool, HostError> {
        Ok(false)
    }
}
