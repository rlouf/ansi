//! Semantic boundary between the harness and an executable environment.

/// Filesystem-backed implementation used by the packaged coding harness.
pub mod filesystem;

use crate::action::{Bash, Edit, Read, RunTests, Search};
use crate::observation::{Observation, WorkspaceObserved};

/// Executes typed canonical actions against an environment.
///
/// A world must revalidate state-changing actions even when generation was
/// constrained by a freshly built action contract.
pub trait World {
    /// Observes ambient workspace state without requiring a model action.
    fn observe(&self) -> WorkspaceObserved;

    /// Reads one known file.
    fn read(&mut self, action: Read) -> Observation;

    /// Searches the workspace.
    fn search(&mut self, action: Search) -> Observation;

    /// Applies one revision-bound exact edit.
    fn edit(&mut self, action: Edit) -> Observation;

    /// Runs discovered tests.
    fn run_tests(&mut self, action: RunTests) -> Observation;

    /// Runs a general command.
    fn bash(&mut self, action: Bash) -> Observation;
}
