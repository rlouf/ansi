//! Owns final dispatch and defensive validation at the side-effect boundary.

use std::error::Error;
use std::fmt;

use crate::actions::Action;
use crate::observations::{Observation, StaleRevision};
use crate::workspace::{EditExecutionResult, Workspace, WorkspaceError};

/// Reports failures that could not be represented as authoritative observations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionError {
    /// Reports a workspace adapter failure.
    Workspace(WorkspaceError),
    /// Reports a finish action incorrectly sent across the side-effect boundary.
    FinishHandledByHarness,
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace(error) => error.fmt(formatter),
            Self::FinishHandledByHarness => {
                formatter.write_str("finish actions are handled by the harness loop")
            }
        }
    }
}

impl Error for ExecutionError {}

impl From<WorkspaceError> for ExecutionError {
    fn from(error: WorkspaceError) -> Self {
        Self::Workspace(error)
    }
}

/// Dispatches one typed action without retaining hidden orchestration state.
#[derive(Debug, Clone, Copy, Default)]
pub struct Executor;

impl Executor {
    /// Creates the stateless side-effect boundary.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Executes exactly one action after rechecking cheap live preconditions.
    ///
    /// # Errors
    ///
    /// Returns a workspace error when the adapter fails, and rejects [`Action::Finish`]
    /// because completion belongs to the harness loop.
    pub fn execute(
        &self,
        workspace: &mut impl Workspace,
        action: Action,
    ) -> Result<Observation, ExecutionError> {
        match action {
            Action::Read(read) => Ok(Observation::ReadResult(workspace.read(read.file)?)),
            Action::Search(search) => {
                Ok(Observation::SearchResult(workspace.search(&search.query)?))
            }
            Action::Edit(edit) => {
                let current_revision = workspace.current_revision(edit.file)?;
                if current_revision.as_ref() != Some(&edit.base_revision) {
                    let workspace_revision = workspace.observe()?.workspace_revision;
                    return Ok(Observation::StaleRevision(StaleRevision {
                        file: edit.file,
                        expected_revision: edit.base_revision,
                        actual_revision: current_revision,
                        workspace_revision,
                    }));
                }
                match workspace.apply_edit(edit)? {
                    EditExecutionResult::Applied(result) => Ok(Observation::EditResult(result)),
                    EditExecutionResult::Rejected(result) => Ok(Observation::EditRejected(result)),
                    EditExecutionResult::Stale(result) => Ok(Observation::StaleRevision(result)),
                }
            }
            Action::RunTests(run) => {
                Ok(Observation::TestRunResult(workspace.run_tests(&run.tests)?))
            }
            Action::Finish(_finish) => Err(ExecutionError::FinishHandledByHarness),
        }
    }
}
