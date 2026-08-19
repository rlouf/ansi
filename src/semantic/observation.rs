//! Typed observations emitted by semantic worlds.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::semantic::action::{Action, SearchOutput};
use crate::semantic::refs::{FileRef, Revision, TestRef, WorkspaceRevision};

/// Current metadata for one workspace file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedFile {
    /// Stable opaque reference assigned by the world.
    pub file: FileRef,
    /// Display path used only for context and diagnostics.
    pub path: PathBuf,
    /// Current content revision.
    pub revision: Revision,
}

/// Current metadata for one discovered test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedTest {
    /// Stable opaque reference assigned by the world.
    pub test: TestRef,
    /// Human-readable test identifier.
    pub name: String,
}

/// Ambient snapshot of the current workspace inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceObserved {
    /// Files currently present in the workspace.
    pub files: Vec<ObservedFile>,
    /// Tests currently discovered in the workspace.
    pub tests: Vec<ObservedTest>,
    /// Revision of the complete observed workspace.
    pub workspace_revision: WorkspaceRevision,
}

/// Contents read from one exact file revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRead {
    /// File that was read.
    pub file: FileRef,
    /// Revision of the returned contents.
    pub revision: Revision,
    /// One-based first line requested by the action.
    pub offset: usize,
    /// Maximum number of lines requested by the action.
    pub limit: usize,
    /// Complete contents used to derive edit candidates.
    pub contents: String,
}

/// Result of creating or overwriting one complete file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWritten {
    /// File that now exists.
    pub file: FileRef,
    /// Previous revision when an existing file was overwritten.
    pub previous_revision: Option<Revision>,
    /// Revision of the resulting contents.
    pub revision: Revision,
    /// Complete resulting contents, retained as a fresh snapshot.
    pub contents: String,
    /// Workspace revision after the write.
    pub workspace_revision: WorkspaceRevision,
}

/// Result of resolving a glob against the current workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesFound {
    /// Glob pattern supplied by the action.
    pub pattern: String,
    /// Known files matched by the glob.
    pub files: Vec<FileRef>,
    /// Workspace revision against which the glob ran.
    pub workspace_revision: WorkspaceRevision,
}

/// One search match in a known file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    /// File containing the match.
    pub file: FileRef,
    /// One-based line number when available.
    pub line: Option<u64>,
    /// Bounded rendered match text.
    pub excerpt: String,
}

/// Result of one semantic workspace search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchCompleted {
    /// Query supplied by the action.
    pub query: String,
    /// Semantic output form requested by the action.
    pub output: SearchOutput,
    /// Matches returned by the world.
    pub matches: Vec<SearchMatch>,
    /// Whether additional matching entries were omitted by the result bound.
    pub truncated: bool,
    /// Workspace revision against which the search ran.
    pub workspace_revision: WorkspaceRevision,
}

/// Result of one successfully applied edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditApplied {
    /// File that changed.
    pub file: FileRef,
    /// Revision required by the action.
    pub previous_revision: Revision,
    /// Revision after the edit.
    pub revision: Revision,
    /// Complete resulting contents, retained as a fresh snapshot.
    pub contents: String,
    /// Workspace revision after the edit.
    pub workspace_revision: WorkspaceRevision,
}

/// Outcome of one discovered test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResult {
    /// Test that ran.
    pub test: TestRef,
    /// Semantic test status.
    pub status: TestStatus,
    /// Bounded diagnostic output.
    pub output: String,
}

/// Semantic status of a discovered test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    /// Test passed.
    Passed,
    /// Test failed.
    Failed,
    /// Test was discovered but skipped.
    Skipped,
}

/// Results of one revision-scoped test run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestsFinished {
    /// Individual test results.
    pub results: Vec<TestResult>,
    /// Workspace revision tested.
    pub workspace_revision: WorkspaceRevision,
}

/// Result of one general command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandFinished {
    /// Command that ran.
    pub command: String,
    /// Process exit code when available.
    pub exit_code: Option<i32>,
    /// Whether the process exceeded its configured deadline.
    pub timed_out: bool,
    /// Bounded standard output.
    pub stdout: String,
    /// Bounded standard error.
    pub stderr: String,
    /// Workspace revision observed after the command.
    pub workspace_revision: WorkspaceRevision,
}

/// Revalidation failure for an action compiled against old state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleAction {
    /// Rejected semantic action.
    pub action: Action,
    /// Revision embedded in the action, when applicable.
    pub expected_revision: Option<Revision>,
    /// Revision found by the executor, when applicable.
    pub actual_revision: Option<Revision>,
    /// Current workspace revision at rejection time.
    pub workspace_revision: WorkspaceRevision,
}

/// Stable model-independent reason an otherwise well-formed action was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionReason {
    /// Action fields violate semantic bounds.
    InvalidArguments,
    /// A path is outside the workspace or traverses a symbolic link.
    InvalidPath,
    /// A selected file or path no longer exists.
    NotFound,
    /// A selected path is not an ordinary file.
    NotAFile,
    /// A selected path is not a directory.
    NotADirectory,
    /// The operation lacks operating-system permission.
    PermissionDenied,
    /// Text content is not valid UTF-8.
    InvalidUtf8,
    /// A glob expression is invalid.
    InvalidGlob,
    /// A regular expression is invalid.
    InvalidRegex,
    /// A file lacks a fresh read snapshot required for mutation.
    MissingSnapshot,
    /// A selected revision is no longer current.
    StaleRevision,
    /// An exact edit target was not found.
    EditTargetNotFound,
    /// An exact edit target matched ambiguously.
    AmbiguousEditTarget,
    /// An action would not change the world.
    NoChange,
    /// Input exceeded a configured semantic bound.
    InputTooLarge,
    /// A process could not be started.
    SpawnFailed,
    /// A process exceeded its deadline.
    Timeout,
    /// The world does not implement this semantic action.
    Unsupported,
    /// Another recoverable I/O failure occurred.
    Io,
}

/// Recoverable result of executor revalidation or semantic failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRejected {
    /// Rejected canonical action.
    pub action: Action,
    /// Stable semantic category.
    pub reason: RejectionReason,
    /// Bounded diagnostic for context and tracing.
    pub message: String,
    /// Current relevant file revision when available.
    pub current_revision: Option<Revision>,
    /// Current workspace revision at rejection time.
    pub workspace_revision: WorkspaceRevision,
}

/// Authoritative world output applied to knowledge after execution or observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "observation", rename_all = "snake_case")]
pub enum Observation {
    /// Reports the current ambient workspace inventory.
    WorkspaceObserved(WorkspaceObserved),
    /// Reports a newly known file snapshot.
    FileRead(FileRead),
    /// Reports a complete file creation or overwrite.
    FileWritten(FileWritten),
    /// Reports known files selected by a glob.
    FilesFound(FilesFound),
    /// Reports semantic search results.
    SearchCompleted(SearchCompleted),
    /// Reports a successfully applied edit.
    EditApplied(EditApplied),
    /// Reports revision-scoped test evidence.
    TestsFinished(TestsFinished),
    /// Reports a general process result.
    CommandFinished(CommandFinished),
    /// Reports executor revalidation against newer state.
    StaleAction(StaleAction),
    /// Reports a recoverable semantic action rejection.
    ActionRejected(ActionRejected),
}
