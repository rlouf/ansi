//! Defines typed observations that can establish authoritative knowledge.

use serde::{Deserialize, Serialize};

use crate::types::{
    FileRef, FileSnapshot, KnownFile, KnownTest, Revision, TestRef, WorkspaceId, WorkspaceRevision,
};

/// Reports one file and its cheaply observed current revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedFile {
    /// Stores the authoritative file record.
    pub file: KnownFile,
    /// Stores the file revision current at observation time.
    pub revision: Revision,
}

impl ObservedFile {
    /// Creates an ambient file observation.
    #[must_use]
    pub const fn new(file: KnownFile, revision: Revision) -> Self {
        Self { file, revision }
    }
}

/// Reports the cheap ambient state of one workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceObserved {
    /// Stores the identity of the observed workspace.
    pub workspace_id: WorkspaceId,
    /// Stores the workspace root for human-facing context.
    pub root: String,
    /// Stores the aggregate revision of this workspace observation.
    pub workspace_revision: WorkspaceRevision,
    /// Stores every file currently known to exist.
    pub files: Vec<ObservedFile>,
    /// Stores current files allowed by workspace edit policy.
    pub editable_files: Vec<FileRef>,
    /// Stores tests cheaply discovered by the workspace.
    pub tests: Vec<KnownTest>,
}

impl WorkspaceObserved {
    /// Creates one complete ambient workspace observation.
    #[must_use]
    pub fn new(
        workspace_id: WorkspaceId,
        root: impl Into<String>,
        workspace_revision: WorkspaceRevision,
        files: Vec<ObservedFile>,
        editable_files: Vec<FileRef>,
        tests: Vec<KnownTest>,
    ) -> Self {
        Self {
            workspace_id,
            root: root.into(),
            workspace_revision,
            files,
            editable_files,
            tests,
        }
    }
}

/// Reports the exact snapshot produced by a read action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    /// Stores the file content and revision observed by the read.
    pub snapshot: FileSnapshot,
}

impl ReadResult {
    /// Creates a typed read result.
    #[must_use]
    pub const fn new(snapshot: FileSnapshot) -> Self {
        Self { snapshot }
    }
}

/// Reports one exact match produced by a search action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    /// Stores the file containing the match.
    pub file: FileRef,
    /// Stores the exact file revision that was searched.
    pub revision: Revision,
    /// Stores the one-based line number of the match.
    pub line_number: usize,
    /// Stores the human-readable matching line.
    pub line: String,
}

/// Reports the typed matches produced by one search action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    /// Stores the query that produced the result.
    pub query: String,
    /// Stores authoritative references and revisions for each match.
    pub matches: Vec<SearchMatch>,
}

/// Reports revisions established by one applied edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditResult {
    /// Stores the file that changed.
    pub file: FileRef,
    /// Stores the revision against which the edit was applied.
    pub previous_revision: Revision,
    /// Stores the revision created by the edit.
    pub new_revision: Revision,
    /// Stores the aggregate workspace revision after the edit.
    pub workspace_revision: WorkspaceRevision,
}

/// Classifies the outcome of one discovered test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    /// Reports a passing test.
    Passed,
    /// Reports an assertion or expected-behavior failure.
    Failed,
    /// Reports a test execution error.
    Error,
}

/// Reports the typed result of one discovered test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestOutcome {
    /// Stores the discovered test that ran.
    pub test: TestRef,
    /// Stores its structured status.
    pub status: TestStatus,
    /// Stores optional human-readable execution detail.
    pub detail: String,
}

/// Reports a test run against one exact workspace revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRunResult {
    /// Stores the typed outcome of each requested test.
    pub outcomes: Vec<TestOutcome>,
    /// Stores the workspace revision proved by this run.
    pub workspace_revision: WorkspaceRevision,
}

impl TestRunResult {
    /// Returns whether a non-empty run passed completely.
    #[must_use]
    pub fn passed(&self) -> bool {
        if self.outcomes.is_empty() {
            return false;
        }
        for outcome in &self.outcomes {
            if outcome.status != TestStatus::Passed {
                return false;
            }
        }
        true
    }
}

/// Reports an edit rejected because the world changed after action generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleRevision {
    /// Stores the file whose revision changed.
    pub file: FileRef,
    /// Stores the revision selected by the model.
    pub expected_revision: Revision,
    /// Stores the current revision, or absence if the file disappeared.
    pub actual_revision: Option<Revision>,
    /// Stores the aggregate workspace revision observed during rejection.
    pub workspace_revision: WorkspaceRevision,
}

/// Classifies a state-independent edit validation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditRejectionReason {
    /// Reports an empty search value.
    EmptySearch,
    /// Reports search text absent from the selected snapshot.
    SearchNotFound,
    /// Reports search text occurring more than once.
    AmbiguousSearch,
    /// Reports a file excluded by workspace edit policy.
    NotEditable,
}

/// Reports an edit rejected before a side effect was attempted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditRejected {
    /// Stores the selected file.
    pub file: FileRef,
    /// Stores the selected revision.
    pub revision: Revision,
    /// Stores the structured rejection reason.
    pub reason: EditRejectionReason,
}

/// Represents every typed result that may update authoritative knowledge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "observation", content = "value", rename_all = "snake_case")]
pub enum Observation {
    /// Carries an ambient workspace observation.
    WorkspaceObserved(WorkspaceObserved),
    /// Carries a successful read result.
    ReadResult(ReadResult),
    /// Carries a successful search result.
    SearchResult(SearchResult),
    /// Carries a successful edit result.
    EditResult(EditResult),
    /// Carries a completed test run.
    TestRunResult(TestRunResult),
    /// Carries a revision-race rejection.
    StaleRevision(StaleRevision),
    /// Carries a semantic edit rejection.
    EditRejected(EditRejected),
}

macro_rules! observation_conversion {
    ($type:ident) => {
        impl From<$type> for Observation {
            fn from(value: $type) -> Self {
                Self::$type(value)
            }
        }
    };
}

observation_conversion!(WorkspaceObserved);
observation_conversion!(ReadResult);
observation_conversion!(SearchResult);
observation_conversion!(EditResult);
observation_conversion!(TestRunResult);
observation_conversion!(StaleRevision);
observation_conversion!(EditRejected);
