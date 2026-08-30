//! Typed observations emitted by semantic worlds.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::semantic::action::{Action, SearchOutput};
use crate::semantic::refs::{FileRef, Revision, WorkspaceRevision};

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

/// Ambient snapshot of the current workspace inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceObserved {
    /// Files currently present in the workspace.
    pub files: Vec<ObservedFile>,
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
    pub contents: Arc<str>,
}

/// Result of creating or overwriting one complete file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWritten {
    /// File that now exists.
    pub file: FileRef,
    /// Current display path of the resulting file.
    pub path: PathBuf,
    /// Previous revision when an existing file was overwritten.
    pub previous_revision: Option<Revision>,
    /// Revision of the resulting contents.
    pub revision: Revision,
    /// Complete resulting contents, retained as a fresh snapshot.
    pub contents: Arc<str>,
}

/// Result of resolving a glob against the current workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesFound {
    /// Glob pattern supplied by the action.
    pub pattern: String,
    /// Known files matched by the glob.
    pub files: Vec<ObservedFile>,
    /// Whether additional matching files were omitted by the result bound.
    pub truncated: bool,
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
    /// Current metadata for every file referenced by `matches`.
    pub files: Vec<ObservedFile>,
    /// Matches returned by the world.
    pub matches: Vec<SearchMatch>,
    /// Whether additional matching entries were omitted by the result bound.
    pub truncated: bool,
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
    pub contents: Arc<str>,
}

/// Result of one general command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandFinished {
    /// Command that ran.
    pub command: String,
    /// Exact terminal state established for the process.
    pub termination: CommandTermination,
    /// Wall-clock execution time measured by the semantic world.
    pub duration_millis: u64,
    /// Bounded standard output.
    pub stdout: String,
    /// Whether standard output exceeded its capture bound.
    pub stdout_truncated: bool,
    /// Bounded standard error.
    pub stderr: String,
    /// Whether standard error exceeded its capture bound.
    pub stderr_truncated: bool,
}

/// Classifies how a command process terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandTermination {
    /// The process exited normally with this status code.
    Exited {
        /// Stores the platform exit status.
        code: i32,
    },
    /// The process terminated because of a signal when known by the platform.
    Signaled {
        /// Stores the Unix signal number when the platform exposes it.
        signal: Option<i32>,
    },
    /// The world killed the process after its configured deadline.
    TimedOut,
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
    /// A process was stopped because the user cancelled the turn.
    Cancelled,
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
    /// Reports a general process result.
    CommandFinished(CommandFinished),
    /// Reports executor revalidation against newer state.
    StaleAction(StaleAction),
    /// Reports a recoverable semantic action rejection.
    ActionRejected(ActionRejected),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct StringFileRead {
        file: FileRef,
        revision: Revision,
        offset: usize,
        limit: usize,
        contents: String,
    }

    #[test]
    fn shared_file_contents_preserve_the_serialized_representation() {
        let file = FileRef::new(crate::semantic::refs::FileId::new(1));
        let shared = FileRead {
            file,
            revision: Revision::new("revision"),
            offset: 1,
            limit: 2_000,
            contents: Arc::from("contents"),
        };
        let owned = StringFileRead {
            file,
            revision: Revision::new("revision"),
            offset: 1,
            limit: 2_000,
            contents: String::from("contents"),
        };
        let mut shared_bytes = Vec::new();
        ciborium::into_writer(&shared, &mut shared_bytes).unwrap();
        let mut owned_bytes = Vec::new();
        ciborium::into_writer(&owned, &mut owned_bytes).unwrap();

        assert_eq!(shared_bytes, owned_bytes);
    }
}
