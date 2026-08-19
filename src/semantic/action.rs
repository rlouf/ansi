//! Typed model-independent actions understood by a world implementation.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::semantic::refs::{FileRef, Revision, TestRef};

/// Exactly one semantic action selected during one model call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "action", rename_all = "snake_case")]
pub enum Action {
    /// Reads one known file.
    Read(Read),
    /// Creates or overwrites one complete file.
    Write(Write),
    /// Applies one atomic revision-bound edit batch.
    Edit(Edit),
    /// Finds workspace files using a glob expression.
    Glob(Glob),
    /// Searches workspace contents.
    Search(Search),
    /// Runs discovered tests.
    RunTests(RunTests),
    /// Runs a general command when no narrower semantic action applies.
    Bash(Bash),
    /// Terminates the trajectory with an explicit status.
    Finish(Finish),
}

/// Reads a bounded range from one file selected by opaque reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
    /// File selected from the current action contract.
    pub file: FileRef,
    /// Optional one-based starting line.
    pub offset: Option<usize>,
    /// Optional maximum number of lines.
    pub limit: Option<usize>,
}

/// Selects whether a complete write creates or overwrites a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WriteTarget {
    /// Creates a previously unknown workspace-relative path.
    Create {
        /// Validated by the world immediately before creation.
        path: PathBuf,
    },
    /// Overwrites one known file revision.
    Overwrite {
        /// Existing file selected from a fresh snapshot.
        file: FileRef,
        /// Revision against which the write was generated.
        base_revision: Revision,
    },
}

/// Creates or overwrites one complete file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Write {
    /// Creation or revision-bound overwrite target.
    pub target: WriteTarget,
    /// Complete resulting contents.
    pub content: String,
}

/// One exact replacement inside an atomic edit action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replacement {
    /// Exact nonempty substring to replace.
    pub search: String,
    /// Replacement text.
    pub replacement: String,
}

/// Applies one or more exact replacements to a known file revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    /// File selected from the current action contract.
    pub file: FileRef,
    /// Revision against which this action was generated.
    pub base_revision: Revision,
    /// Atomic replacement batch.
    pub replacements: Vec<Replacement>,
    /// Replaces every match for each search string when true.
    pub replace_all: bool,
}

/// Finds files through a bounded glob operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Glob {
    /// Glob expression.
    pub pattern: String,
    /// Optional workspace-relative directory scope.
    pub path: Option<PathBuf>,
}

/// Model-independent search output mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchOutput {
    /// Returns matching content and optional context.
    Content,
    /// Returns only file identities containing matches.
    #[default]
    FilesWithMatches,
    /// Returns match counts by file.
    Count,
}

/// Searches workspace contents for one nonempty expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Search {
    /// Regular-expression query interpreted by the world.
    pub pattern: String,
    /// Optional workspace-relative file or directory scope.
    pub path: Option<PathBuf>,
    /// Optional file glob filter.
    pub glob: Option<String>,
    /// Model-independent output selection.
    pub output: SearchOutput,
    /// Lines of context before each match.
    pub before: usize,
    /// Lines of context after each match.
    pub after: usize,
    /// Whether matching is case-insensitive.
    pub case_insensitive: bool,
    /// Optional language/file-type filter.
    pub file_type: Option<String>,
    /// Optional maximum number of returned entries; zero means all.
    pub head_limit: Option<usize>,
    /// Entry offset for pagination.
    pub offset: usize,
    /// Whether the expression may match across lines.
    pub multiline: bool,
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
    /// Optional bounded execution deadline in milliseconds.
    pub timeout_millis: Option<u64>,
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
