//! Isolated Git worktrees, write-scope constraints, and workspace landing
//! policies for `ansi`.
//!
//! Without this crate, Git isolation for delegated children and autonomous
//! daemon runs would be intertwined with the runtime actor and database. Keeping
//! it standalone lets both surfaces share one tested Git boundary with
//! deterministic conflict preservation and crash-recovery checks.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

mod child;
mod delivery;
mod git;
mod glob;
mod scope;
mod staged;

use std::fmt;
use std::path::PathBuf;

pub use child::ChildWorkspace;
pub use delivery::{
    DELIVERY_TRAILER_KEY, IsolatedWorktree, LandingOutcome, LandingPolicy, PreparedDelivery,
    find_delivery_commit, recover_landing,
};
pub use scope::WriteScope;
pub use staged::{
    ApplyConflictPolicy, Changeset, CommitReport, OnConflict, StageLandingOutcome,
    StageLandingPolicy, StageMeta, StagedWorkspace, touched_paths,
};

/// Classifies failures returned by worktree preparation, scoping, and landing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorktreeErrorKind {
    /// A repository precondition failed (non-repo, unborn HEAD, unfinished merge,
    /// sparse checkout, submodule, or existing destination).
    Precondition,
    /// A branch name or ref did not satisfy Git ref rules.
    InvalidBranch,
    /// A write-scope glob pattern was malformed or escaped the repository root.
    InvalidScope,
    /// The agent modified paths outside its declared [`WriteScope`].
    OutOfScope {
        /// Repository-relative paths that violated the write scope.
        paths: Vec<String>,
    },
    /// Cherry-picking onto the target branch conflicted; the worktree and branch
    /// were preserved for inspection or human takeover.
    Conflict {
        /// Branch holding the squashed commit that could not be landed cleanly.
        branch: String,
        /// Preserved worktree directory on disk.
        worktree: PathBuf,
    },
    /// A Git command exited with a non-zero status.
    Git,
    /// A filesystem or UTF-8 I/O failure occurred.
    Io,
}

/// Reports an error from Git worktree isolation, scope checks, or landing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorktreeError {
    kind: WorktreeErrorKind,
    detail: String,
}

impl WorktreeError {
    /// Creates a new error with a structured kind and human-readable detail.
    pub fn new(kind: WorktreeErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    /// Returns the structured classification of this failure.
    pub fn kind(&self) -> &WorktreeErrorKind {
        &self.kind
    }

    /// Returns the human-readable failure message.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    pub(crate) fn precondition(detail: impl Into<String>) -> Self {
        Self::new(WorktreeErrorKind::Precondition, detail)
    }

    pub(crate) fn invalid_scope(detail: impl Into<String>) -> Self {
        Self::new(WorktreeErrorKind::InvalidScope, detail)
    }

    pub(crate) fn out_of_scope(paths: Vec<String>) -> Self {
        let joined = paths.join(", ");
        Self::new(
            WorktreeErrorKind::OutOfScope { paths },
            format!("agent modified paths outside its declared write scope: {joined}"),
        )
    }

    pub(crate) fn conflict(branch: String, worktree: PathBuf, detail: impl Into<String>) -> Self {
        Self::new(
            WorktreeErrorKind::Conflict { branch, worktree },
            detail.into(),
        )
    }
}

impl fmt::Display for WorktreeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for WorktreeError {}

impl From<std::io::Error> for WorktreeError {
    fn from(error: std::io::Error) -> Self {
        Self::new(WorktreeErrorKind::Io, error.to_string())
    }
}

impl From<std::path::StripPrefixError> for WorktreeError {
    fn from(error: std::path::StripPrefixError) -> Self {
        Self::new(WorktreeErrorKind::Io, error.to_string())
    }
}
