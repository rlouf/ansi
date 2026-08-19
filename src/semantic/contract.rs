//! Derives and validates the model's legal next actions from current knowledge.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::semantic::action::{Action, FinishStatus, WriteTarget};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::refs::{FileRef, Revision, TestRef, WorkspaceRevision};

/// Dynamic edit domain for one freshly read file snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditTargetContract {
    file: FileRef,
    base_revision: Revision,
    contents: String,
}

impl EditTargetContract {
    /// Returns the editable file.
    #[must_use]
    pub const fn file(&self) -> FileRef {
        self.file
    }

    /// Returns the only revision valid for a generated edit.
    #[must_use]
    pub const fn base_revision(&self) -> &Revision {
        &self.base_revision
    }

    /// Returns the source domain from which nonempty search strings may be selected.
    #[must_use]
    pub fn contents(&self) -> &str {
        &self.contents
    }
}

/// Complete semantic action space for one knowledge-state revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionContract {
    workspace_revision: Option<WorkspaceRevision>,
    readable_files: BTreeSet<FileRef>,
    file_labels: BTreeMap<FileRef, PathBuf>,
    editable_files: BTreeMap<FileRef, EditTargetContract>,
    runnable_tests: BTreeSet<TestRef>,
    test_labels: BTreeMap<TestRef, String>,
    search_available: bool,
    glob_available: bool,
    create_available: bool,
    bash_available: bool,
    finish_statuses: BTreeSet<FinishStatus>,
}

impl ActionContract {
    /// Returns the workspace revision against which this contract was derived.
    #[must_use]
    pub const fn workspace_revision(&self) -> Option<&WorkspaceRevision> {
        self.workspace_revision.as_ref()
    }

    /// Returns every currently selectable file reference for `Read`.
    #[must_use]
    pub const fn readable_files(&self) -> &BTreeSet<FileRef> {
        &self.readable_files
    }

    /// Returns the authoritative model-facing path label for a selectable file.
    #[must_use]
    pub fn file_label(&self, file: FileRef) -> Option<&Path> {
        self.file_labels.get(&file).map(PathBuf::as_path)
    }

    /// Returns every current file-reference-to-path mapping.
    #[must_use]
    pub const fn file_labels(&self) -> &BTreeMap<FileRef, PathBuf> {
        &self.file_labels
    }

    /// Returns fresh revision-bound edit domains by file reference.
    #[must_use]
    pub const fn editable_files(&self) -> &BTreeMap<FileRef, EditTargetContract> {
        &self.editable_files
    }

    /// Returns every currently selectable discovered test.
    #[must_use]
    pub const fn runnable_tests(&self) -> &BTreeSet<TestRef> {
        &self.runnable_tests
    }

    /// Returns the authoritative model-facing label for a selectable test.
    #[must_use]
    pub fn test_label(&self, test: TestRef) -> Option<&str> {
        self.test_labels.get(&test).map(String::as_str)
    }

    /// Returns every current test-reference-to-label mapping.
    #[must_use]
    pub const fn test_labels(&self) -> &BTreeMap<TestRef, String> {
        &self.test_labels
    }

    /// Returns whether semantic search is available.
    #[must_use]
    pub const fn search_available(&self) -> bool {
        self.search_available
    }

    /// Returns whether file creation is available.
    #[must_use]
    pub const fn create_available(&self) -> bool {
        self.create_available
    }

    /// Returns whether glob discovery is available.
    #[must_use]
    pub const fn glob_available(&self) -> bool {
        self.glob_available
    }

    /// Returns whether general Bash fallback is available.
    #[must_use]
    pub const fn bash_available(&self) -> bool {
        self.bash_available
    }

    /// Returns terminal statuses available under current evidence.
    #[must_use]
    pub const fn finish_statuses(&self) -> &BTreeSet<FinishStatus> {
        &self.finish_statuses
    }

    /// Checks one lowered action against this exact contract.
    pub fn validate(&self, action: &Action) -> Result<(), ContractViolation> {
        match action {
            Action::Read(read) => {
                if !self.readable_files.contains(&read.file) {
                    return Err(ContractViolation::UnreadableFile { file: read.file });
                }
                if read.offset == Some(0) || read.limit == Some(0) {
                    return Err(ContractViolation::InvalidReadRange);
                }
                Ok(())
            }
            Action::Write(write) => match &write.target {
                WriteTarget::Create { path } => {
                    if !self.create_available {
                        return Err(ContractViolation::UnavailableAction { action: "write" });
                    }
                    if path.as_os_str().is_empty() || path.is_absolute() {
                        return Err(ContractViolation::InvalidCreatePath);
                    }
                    Ok(())
                }
                WriteTarget::Overwrite {
                    file,
                    base_revision,
                } => {
                    let Some(target) = self.editable_files.get(file) else {
                        return Err(ContractViolation::UneditableFile { file: *file });
                    };
                    if base_revision != &target.base_revision {
                        return Err(ContractViolation::StaleEditRevision {
                            expected: target.base_revision.clone(),
                            supplied: base_revision.clone(),
                        });
                    }
                    Ok(())
                }
            },
            Action::Glob(glob) => {
                if !self.glob_available {
                    Err(ContractViolation::UnavailableAction { action: "glob" })
                } else if glob.pattern.is_empty() {
                    Err(ContractViolation::EmptyGlobPattern)
                } else {
                    Ok(())
                }
            }
            Action::Search(search) => {
                if !self.search_available {
                    Err(ContractViolation::UnavailableAction { action: "search" })
                } else if search.pattern.is_empty() {
                    Err(ContractViolation::EmptySearchQuery)
                } else {
                    Ok(())
                }
            }
            Action::Edit(edit) => {
                let Some(target) = self.editable_files.get(&edit.file) else {
                    return Err(ContractViolation::UneditableFile { file: edit.file });
                };
                if edit.base_revision != target.base_revision {
                    return Err(ContractViolation::StaleEditRevision {
                        expected: target.base_revision.clone(),
                        supplied: edit.base_revision.clone(),
                    });
                }
                if edit.replacements.is_empty() {
                    return Err(ContractViolation::EmptyEditBatch);
                }
                for replacement in &edit.replacements {
                    if replacement.search.is_empty() {
                        return Err(ContractViolation::EmptyEditSearch);
                    }
                    if replacement.search == replacement.replacement {
                        return Err(ContractViolation::NoChange);
                    }
                    if !target.contents.contains(&replacement.search) {
                        return Err(ContractViolation::EditSearchNotInSnapshot);
                    }
                }
                Ok(())
            }
            Action::RunTests(run) => {
                if run.tests.is_empty() {
                    return Err(ContractViolation::EmptyTestSelection);
                }
                let mut seen = BTreeSet::new();
                for test in &run.tests {
                    if !seen.insert(*test) {
                        return Err(ContractViolation::DuplicateTest { test: *test });
                    }
                    if !self.runnable_tests.contains(test) {
                        return Err(ContractViolation::UnknownTest { test: *test });
                    }
                }
                Ok(())
            }
            Action::Bash(bash) => {
                if !self.bash_available {
                    Err(ContractViolation::UnavailableAction { action: "bash" })
                } else if bash.command.trim().is_empty() {
                    Err(ContractViolation::EmptyCommand)
                } else {
                    Ok(())
                }
            }
            Action::Finish(finish) => {
                if finish.summary.trim().is_empty() {
                    return Err(ContractViolation::EmptyFinishSummary);
                }
                if self.finish_statuses.contains(&finish.status) {
                    Ok(())
                } else {
                    Err(ContractViolation::UnavailableFinishStatus {
                        status: finish.status,
                    })
                }
            }
        }
    }
}

/// Builds the model's legal next-action domain from authoritative knowledge.
#[must_use]
pub fn build_contract(state: &KnowledgeState) -> ActionContract {
    let readable_files = state
        .files()
        .values()
        .filter(|file| file.is_present())
        .map(|file| file.reference())
        .collect();
    let file_labels = state
        .files()
        .values()
        .filter(|file| file.is_present())
        .map(|file| (file.reference(), file.path().to_path_buf()))
        .collect();
    let editable_files = state
        .files()
        .values()
        .filter(|file| file.is_present())
        .filter_map(|file| {
            let snapshot = state.fresh_snapshot(file.reference())?;
            Some((
                file.reference(),
                EditTargetContract {
                    file: file.reference(),
                    base_revision: snapshot.revision().clone(),
                    contents: snapshot.contents().to_owned(),
                },
            ))
        })
        .collect();
    let runnable_tests = state
        .tests()
        .values()
        .filter(|test| test.is_present())
        .map(|test| test.reference())
        .collect();
    let test_labels = state
        .tests()
        .values()
        .filter(|test| test.is_present())
        .map(|test| (test.reference(), test.name().to_owned()))
        .collect();
    let mut finish_statuses = BTreeSet::from([FinishStatus::Blocked]);
    if state.has_current_passing_evidence() {
        finish_statuses.insert(FinishStatus::Fixed);
    }
    ActionContract {
        workspace_revision: state.workspace_revision().cloned(),
        readable_files,
        file_labels,
        editable_files,
        runnable_tests,
        test_labels,
        search_available: true,
        glob_available: true,
        create_available: true,
        bash_available: true,
        finish_statuses,
    }
}

/// Reports why a lowered action is outside a knowledge-derived contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractViolation {
    /// The action kind is absent from this contract.
    UnavailableAction {
        /// Stable semantic action name.
        action: &'static str,
    },
    /// A read selected a file not present in the current workspace.
    UnreadableFile {
        /// Rejected file reference.
        file: FileRef,
    },
    /// An edit selected a file without a fresh snapshot.
    UneditableFile {
        /// Rejected file reference.
        file: FileRef,
    },
    /// An edit supplied a revision other than the contract's singleton revision.
    StaleEditRevision {
        /// Current contract revision.
        expected: Revision,
        /// Model-supplied revision.
        supplied: Revision,
    },
    /// A search query was empty.
    EmptySearchQuery,
    /// A glob pattern was empty.
    EmptyGlobPattern,
    /// A read range used zero for a one-based/bounded field.
    InvalidReadRange,
    /// A create path was empty or absolute.
    InvalidCreatePath,
    /// An edit contained no replacements.
    EmptyEditBatch,
    /// An edit search string was empty.
    EmptyEditSearch,
    /// An edit search string is not a substring of its fresh snapshot.
    EditSearchNotInSnapshot,
    /// An edit replacement would not change contents.
    NoChange,
    /// No tests were selected.
    EmptyTestSelection,
    /// One test was selected more than once.
    DuplicateTest {
        /// Duplicated test reference.
        test: TestRef,
    },
    /// A test was not discovered in the current workspace.
    UnknownTest {
        /// Rejected test reference.
        test: TestRef,
    },
    /// A general command was empty.
    EmptyCommand,
    /// A finish summary was empty.
    EmptyFinishSummary,
    /// A terminal status was not unlocked by current evidence.
    UnavailableFinishStatus {
        /// Rejected terminal status.
        status: FinishStatus,
    },
}

impl fmt::Display for ContractViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnavailableAction { action } => write!(formatter, "{action} is unavailable"),
            Self::UnreadableFile { file } => write!(formatter, "{file} is not readable"),
            Self::UneditableFile { file } => {
                write!(formatter, "{file} has no fresh read snapshot")
            }
            Self::StaleEditRevision { expected, supplied } => write!(
                formatter,
                "edit revision {supplied} does not match current snapshot {expected}"
            ),
            Self::EmptySearchQuery => formatter.write_str("search query cannot be empty"),
            Self::EmptyGlobPattern => formatter.write_str("glob pattern cannot be empty"),
            Self::InvalidReadRange => formatter.write_str("read offset and limit must be nonzero"),
            Self::InvalidCreatePath => {
                formatter.write_str("create path must be nonempty and workspace-relative")
            }
            Self::EmptyEditBatch => formatter.write_str("edit requires at least one replacement"),
            Self::EmptyEditSearch => formatter.write_str("edit search cannot be empty"),
            Self::EditSearchNotInSnapshot => {
                formatter.write_str("edit search is not present in the fresh snapshot")
            }
            Self::NoChange => formatter.write_str("edit replacement would not change contents"),
            Self::EmptyTestSelection => formatter.write_str("at least one test must be selected"),
            Self::DuplicateTest { test } => write!(formatter, "{test} was selected more than once"),
            Self::UnknownTest { test } => write!(formatter, "{test} is not currently discovered"),
            Self::EmptyCommand => formatter.write_str("command cannot be empty"),
            Self::EmptyFinishSummary => formatter.write_str("finish summary cannot be empty"),
            Self::UnavailableFinishStatus { status } => {
                write!(formatter, "finish status {status:?} is unavailable")
            }
        }
    }
}

impl Error for ContractViolation {}
