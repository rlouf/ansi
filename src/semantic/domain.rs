//! Derives and validates the model's legal next actions from current knowledge.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::semantic::action::{Action, WriteTarget};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::refs::{FileRef, Revision, WorkspaceRevision};

/// Describes one freshly read file revision that may be edited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditableFile {
    file: FileRef,
    base_revision: Revision,
}

impl EditableFile {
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
}

/// Complete semantic action space for one knowledge-state revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionDomain {
    workspace_revision: Option<WorkspaceRevision>,
    readable_files: BTreeSet<FileRef>,
    file_labels: BTreeMap<FileRef, PathBuf>,
    editable_files: BTreeMap<FileRef, EditableFile>,
    search_available: bool,
    glob_available: bool,
    create_available: bool,
    bash_available: bool,
}

/// Carries one canonical action authorized against current knowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionPermit(Action);

impl ActionPermit {
    /// Returns the authorized canonical action.
    #[must_use]
    pub const fn action(&self) -> &Action {
        &self.0
    }

    /// Consumes the permit and returns its canonical action.
    #[must_use]
    pub fn into_action(self) -> Action {
        self.0
    }
}

impl ActionDomain {
    /// Returns the workspace revision against which this domain was derived.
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
    pub const fn editable_files(&self) -> &BTreeMap<FileRef, EditableFile> {
        &self.editable_files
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

    /// Checks one lowered action against this exact domain.
    pub fn validate(&self, action: &Action) -> Result<(), AuthorizationError> {
        match action {
            Action::Read(read) => {
                if !self.readable_files.contains(&read.file) {
                    return Err(AuthorizationError::UnreadableFile { file: read.file });
                }
                if read.offset == Some(0) || read.limit == Some(0) {
                    return Err(AuthorizationError::InvalidReadRange);
                }
                Ok(())
            }
            Action::Write(write) => match &write.target {
                WriteTarget::Create { path } => {
                    if !self.create_available {
                        return Err(AuthorizationError::UnavailableAction { action: "write" });
                    }
                    if path.as_os_str().is_empty() || path.is_absolute() {
                        return Err(AuthorizationError::InvalidCreatePath);
                    }
                    Ok(())
                }
                WriteTarget::Overwrite {
                    file,
                    base_revision,
                } => {
                    let Some(target) = self.editable_files.get(file) else {
                        return Err(AuthorizationError::UneditableFile { file: *file });
                    };
                    if base_revision != &target.base_revision {
                        return Err(AuthorizationError::StaleEditRevision {
                            expected: target.base_revision.clone(),
                            supplied: base_revision.clone(),
                        });
                    }
                    Ok(())
                }
            },
            Action::Glob(glob) => {
                if !self.glob_available {
                    Err(AuthorizationError::UnavailableAction { action: "glob" })
                } else if glob.pattern.is_empty() {
                    Err(AuthorizationError::EmptyGlobPattern)
                } else {
                    Ok(())
                }
            }
            Action::Search(search) => {
                if !self.search_available {
                    Err(AuthorizationError::UnavailableAction { action: "search" })
                } else if search.pattern.is_empty() {
                    Err(AuthorizationError::EmptySearchQuery)
                } else {
                    Ok(())
                }
            }
            Action::Edit(edit) => {
                let Some(target) = self.editable_files.get(&edit.file) else {
                    return Err(AuthorizationError::UneditableFile { file: edit.file });
                };
                if edit.base_revision != target.base_revision {
                    return Err(AuthorizationError::StaleEditRevision {
                        expected: target.base_revision.clone(),
                        supplied: edit.base_revision.clone(),
                    });
                }
                if edit.replacements.is_empty() {
                    return Err(AuthorizationError::EmptyEditBatch);
                }
                for replacement in &edit.replacements {
                    if replacement.search.is_empty() {
                        return Err(AuthorizationError::EmptyEditSearch);
                    }
                    if replacement.search == replacement.replacement {
                        return Err(AuthorizationError::NoChange);
                    }
                }
                Ok(())
            }
            Action::Bash(bash) => {
                if !self.bash_available {
                    Err(AuthorizationError::UnavailableAction { action: "bash" })
                } else if bash.command.trim().is_empty() {
                    Err(AuthorizationError::EmptyCommand)
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Authorizes one action against this domain and current knowledge.
    ///
    /// # Errors
    ///
    /// Returns [`AuthorizationError`] when the action is structurally invalid,
    /// revision-stale, or refers to edit text absent from the pinned snapshot.
    pub fn authorize(
        &self,
        action: &Action,
        knowledge: &KnowledgeState,
    ) -> Result<ActionPermit, AuthorizationError> {
        self.validate(action)?;
        match action {
            Action::Edit(edit) => {
                let Some(snapshot) = knowledge.fresh_snapshot(edit.file) else {
                    return Err(AuthorizationError::UneditableFile { file: edit.file });
                };
                if snapshot.revision() != &edit.base_revision {
                    return Err(AuthorizationError::UneditableFile { file: edit.file });
                }
                for replacement in &edit.replacements {
                    if !snapshot.contents().contains(&replacement.search) {
                        return Err(AuthorizationError::EditSearchNotInSnapshot);
                    }
                }
            }
            Action::Read(_read) => {}
            Action::Write(_write) => {}
            Action::Glob(_glob) => {}
            Action::Search(_search) => {}
            Action::Bash(_bash) => {}
        }
        Ok(ActionPermit(action.clone()))
    }
}

/// Builds the model's legal next-action domain from authoritative knowledge.
#[must_use]
pub fn derive_action_domain(state: &KnowledgeState) -> ActionDomain {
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
                EditableFile {
                    file: file.reference(),
                    base_revision: snapshot.revision().clone(),
                },
            ))
        })
        .collect();
    ActionDomain {
        workspace_revision: state.workspace_revision().cloned(),
        readable_files,
        file_labels,
        editable_files,
        search_available: true,
        glob_available: true,
        create_available: true,
        bash_available: true,
    }
}

/// Reports why a lowered action is outside a knowledge-derived domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizationError {
    /// The action kind is absent from this domain.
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
    /// An edit supplied a revision other than the domain's singleton revision.
    StaleEditRevision {
        /// Current domain revision.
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
    /// A general command was empty.
    EmptyCommand,
}

impl fmt::Display for AuthorizationError {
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
            Self::EmptyCommand => formatter.write_str("command cannot be empty"),
        }
    }
}

impl Error for AuthorizationError {}
