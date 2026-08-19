//! Typed model-independent actions understood by a world implementation.

use serde::{Deserialize, Serialize};

use crate::refs::{FileRef, Revision, TestRef};

/// Exactly one semantic action selected during one model step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "action", rename_all = "snake_case")]
pub enum Action {
    /// Reads one known file.
    Read(Read),
    /// Searches workspace contents.
    Search(Search),
    /// Applies one exact revision-bound replacement.
    Edit(Edit),
    /// Runs discovered tests.
    RunTests(RunTests),
    /// Runs a general command when no narrower semantic action applies.
    Bash(Bash),
    /// Terminates the trajectory with an explicit status.
    Finish(Finish),
}

/// Reads one file selected by opaque reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
    /// File selected from the current action contract.
    pub file: FileRef,
}

/// Searches workspace contents for one nonempty query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Search {
    /// Literal or regular-expression query interpreted by the world.
    pub query: String,
}

/// Applies an exact replacement to a known file revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    /// File selected from the current action contract.
    pub file: FileRef,
    /// Revision against which this action was generated.
    pub base_revision: Revision,
    /// Exact nonempty substring to replace.
    pub search: String,
    /// Replacement text.
    pub replacement: String,
}

/// Runs one or more tests selected by opaque references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTests {
    /// Discovered tests selected from the current action contract.
    pub tests: Vec<TestRef>,
}

/// Runs one general shell command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bash {
    /// Command passed to the world's process executor.
    pub command: String,
}

/// Terminates one trajectory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finish {
    /// Claimed terminal state.
    pub status: FinishStatus,
    /// Human-readable terminal summary.
    pub summary: String,
}

/// Status claimed by a terminal action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishStatus {
    /// Claims the task is fixed and supported by current evidence.
    Fixed,
    /// Stops because the task cannot safely progress.
    Blocked,
}
