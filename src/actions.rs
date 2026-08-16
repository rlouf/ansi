//! Defines the statically typed algebra of actions available to a model.

use serde::{Deserialize, Serialize};

use crate::types::{FileRef, Revision, TestRef};

/// Represents exactly one action selected for an executor boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", content = "arguments", rename_all = "snake_case")]
pub enum Action {
    /// Reads one authoritative file reference.
    Read(Read),
    /// Searches lazy workspace content.
    Search(Search),
    /// Replaces text against an exact file revision.
    Edit(Edit),
    /// Runs a non-empty set of discovered tests.
    RunTests(RunTests),
    /// Explicitly terminates the harness loop.
    Finish(Finish),
}

/// Identifies one canonical operation independently of its model presentation.
///
/// # Examples
///
/// ```
/// use harness::actions::ActionKind;
///
/// assert_eq!(ActionKind::Read, ActionKind::Read);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Identifies a [`Read`] action.
    Read,
    /// Identifies a [`Search`] action.
    Search,
    /// Identifies an [`Edit`] action.
    Edit,
    /// Identifies a [`RunTests`] action.
    RunTests,
    /// Identifies a [`Finish`] action.
    Finish,
}

impl Action {
    /// Returns the canonical operation selected by this action.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::actions::{Action, ActionKind, Search};
    ///
    /// let action = Action::Search(Search::new("retry"));
    /// assert_eq!(action.kind(), ActionKind::Search);
    /// ```
    #[must_use]
    pub const fn kind(&self) -> ActionKind {
        match self {
            Self::Read(_read) => ActionKind::Read,
            Self::Search(_search) => ActionKind::Search,
            Self::Edit(_edit) => ActionKind::Edit,
            Self::RunTests(_run_tests) => ActionKind::RunTests,
            Self::Finish(_finish) => ActionKind::Finish,
        }
    }
}

/// Requests the contents of one known file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
    /// Selects a file from the current readable runtime domain.
    pub file: FileRef,
}

impl Read {
    /// Creates a read action for one file reference.
    #[must_use]
    pub const fn new(file: FileRef) -> Self {
        Self { file }
    }
}

/// Requests lazy text search across the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Search {
    /// Stores the non-empty query selected by the model.
    pub query: String,
}

impl Search {
    /// Creates a search action.
    #[must_use]
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
        }
    }
}

/// Requests one revision-checked exact text replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    /// Selects a file whose current snapshot is editable.
    pub file: FileRef,
    /// Pins the action to the exact revision read by the harness.
    pub base_revision: Revision,
    /// Selects a non-empty unique substring of the pinned snapshot.
    pub search: String,
    /// Supplies the replacement text.
    pub replacement: String,
}

impl Edit {
    /// Creates a revision-checked edit action.
    #[must_use]
    pub fn new(
        file: FileRef,
        base_revision: Revision,
        search: impl Into<String>,
        replacement: impl Into<String>,
    ) -> Self {
        Self {
            file,
            base_revision,
            search: search.into(),
            replacement: replacement.into(),
        }
    }
}

/// Requests execution of discovered tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTests {
    /// Selects tests from the current runnable runtime domain.
    pub tests: Vec<TestRef>,
}

impl RunTests {
    /// Creates a test-run action.
    #[must_use]
    pub fn new(tests: Vec<TestRef>) -> Self {
        Self { tests }
    }
}

/// Terminates the loop with an explicit evidence-sensitive status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finish {
    /// Selects a completion status allowed by the current action contract.
    pub status: FinishStatus,
    /// Supplies the model's human-readable outcome summary.
    pub summary: String,
}

impl Finish {
    /// Creates an explicit finish action.
    #[must_use]
    pub fn new(status: FinishStatus, summary: impl Into<String>) -> Self {
        Self {
            status,
            summary: summary.into(),
        }
    }
}

/// Classifies an explicit harness-loop outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishStatus {
    /// Reports a fix supported by current-revision evidence.
    Fixed,
    /// Reports that the task required no external change.
    NoChangeRequired,
    /// Reports that the task cannot proceed.
    Blocked,
}
