//! Authoritative accumulated knowledge derived only from typed observations.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::semantic::observation::{
    EditApplied, FileRead, FileWritten, Observation, ObservedFile, WorkspaceObserved,
};
use crate::semantic::refs::{FileId, FileRef, Revision, WorkspaceRevision};

/// Current metadata known about one file identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownFile {
    reference: FileRef,
    path: PathBuf,
    present: bool,
}

impl KnownFile {
    /// Returns the opaque file reference.
    #[must_use]
    pub const fn reference(&self) -> FileRef {
        self.reference
    }

    /// Returns the last observed display path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns whether the file was present in the latest workspace observation.
    #[must_use]
    pub const fn is_present(&self) -> bool {
        self.present
    }
}

/// Complete contents known for one current file revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    file: FileRef,
    revision: Revision,
    contents: Arc<str>,
}

impl FileSnapshot {
    /// Returns the snapshotted file.
    #[must_use]
    pub const fn file(&self) -> FileRef {
        self.file
    }

    /// Returns the immutable content revision.
    #[must_use]
    pub const fn revision(&self) -> &Revision {
        &self.revision
    }

    /// Returns the complete snapshotted contents.
    #[must_use]
    pub fn contents(&self) -> &str {
        &self.contents
    }
}

/// Authoritative runtime state accumulated from world observations.
///
/// A snapshot remains available only while its revision is current.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeState {
    files: HashMap<FileId, KnownFile>,
    current_revisions: HashMap<FileId, Revision>,
    snapshots: HashMap<FileId, FileSnapshot>,
    workspace_revision: Option<WorkspaceRevision>,
}

impl KnowledgeState {
    /// Creates an empty state before the first ambient observation.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one authoritative observation.
    pub fn apply(&mut self, observation: &Observation) {
        match observation {
            Observation::WorkspaceObserved(observed) => self.apply_workspace(observed),
            Observation::FileRead(read) => self.apply_file_read(read),
            Observation::FileWritten(write) => self.apply_write(write),
            Observation::FilesFound(files) => {
                self.workspace_revision = Some(files.workspace_revision.clone());
            }
            Observation::SearchCompleted(search) => {
                self.workspace_revision = Some(search.workspace_revision.clone());
            }
            Observation::EditApplied(edit) => self.apply_edit(edit),
            Observation::CommandFinished(command) => {
                self.workspace_revision = Some(command.workspace_revision.clone());
            }
            Observation::StaleAction(stale) => {
                self.workspace_revision = Some(stale.workspace_revision.clone());
                match (stale_action_file(&stale.action), &stale.actual_revision) {
                    (Some(file), Some(actual)) => {
                        self.update_current_revision(file, actual.clone());
                    }
                    (Some(file), None) => self.remove_current_revision(file),
                    (None, Some(_actual)) => {}
                    (None, None) => {}
                }
            }
            Observation::ActionRejected(rejected) => {
                self.workspace_revision = Some(rejected.workspace_revision.clone());
                match (
                    stale_action_file(&rejected.action),
                    &rejected.current_revision,
                ) {
                    (Some(file), Some(current)) => {
                        self.update_current_revision(file, current.clone());
                    }
                    (Some(file), None) => self.remove_current_revision(file),
                    (None, Some(_current)) => {}
                    (None, None) => {}
                }
            }
        }
    }

    /// Returns the latest observed workspace revision.
    #[must_use]
    pub const fn workspace_revision(&self) -> Option<&WorkspaceRevision> {
        self.workspace_revision.as_ref()
    }

    /// Returns all current and historical known files.
    #[must_use]
    pub const fn files(&self) -> &HashMap<FileId, KnownFile> {
        &self.files
    }

    /// Returns the current observed revision of one file.
    #[must_use]
    pub fn current_revision(&self, file: FileRef) -> Option<&Revision> {
        self.current_revisions.get(&file.id())
    }

    /// Returns the snapshot that is both read and still current.
    #[must_use]
    pub fn fresh_snapshot(&self, file: FileRef) -> Option<&FileSnapshot> {
        let known = self.files.get(&file.id())?;
        if !known.present {
            return None;
        }
        let revision = self.current_revisions.get(&file.id())?;
        let snapshot = self.snapshots.get(&file.id())?;
        if snapshot.revision() != revision {
            return None;
        }
        Some(snapshot)
    }

    fn apply_workspace(&mut self, observed: &WorkspaceObserved) {
        for known in self.files.values_mut() {
            known.present = false;
        }
        let mut present_files = HashSet::with_capacity(observed.files.len());
        for file in &observed.files {
            self.upsert_file(file);
            present_files.insert(file.file.id());
        }
        self.current_revisions
            .retain(|file, _revision| present_files.contains(file));
        self.snapshots.retain(|file, snapshot| {
            let Some(revision) = self.current_revisions.get(file) else {
                return false;
            };
            snapshot.revision() == revision
        });

        self.workspace_revision = Some(observed.workspace_revision.clone());
    }

    fn upsert_file(&mut self, observed: &ObservedFile) {
        self.files.insert(
            observed.file.id(),
            KnownFile {
                reference: observed.file,
                path: observed.path.clone(),
                present: true,
            },
        );
        self.update_current_revision(observed.file, observed.revision.clone());
    }

    fn apply_file_read(&mut self, read: &FileRead) {
        self.current_revisions
            .insert(read.file.id(), read.revision.clone());
        self.snapshots.insert(
            read.file.id(),
            FileSnapshot {
                file: read.file,
                revision: read.revision.clone(),
                contents: read.contents.clone(),
            },
        );
    }

    fn apply_edit(&mut self, edit: &EditApplied) {
        self.current_revisions
            .insert(edit.file.id(), edit.revision.clone());
        self.snapshots.insert(
            edit.file.id(),
            FileSnapshot {
                file: edit.file,
                revision: edit.revision.clone(),
                contents: edit.contents.clone(),
            },
        );
        self.workspace_revision = Some(edit.workspace_revision.clone());
    }

    fn apply_write(&mut self, write: &FileWritten) {
        self.current_revisions
            .insert(write.file.id(), write.revision.clone());
        self.snapshots.insert(
            write.file.id(),
            FileSnapshot {
                file: write.file,
                revision: write.revision.clone(),
                contents: write.contents.clone(),
            },
        );
        self.workspace_revision = Some(write.workspace_revision.clone());
    }

    fn update_current_revision(&mut self, file: FileRef, revision: Revision) {
        self.current_revisions.insert(file.id(), revision.clone());
        let retain = match self.snapshots.get(&file.id()) {
            Some(snapshot) => snapshot.revision() == &revision,
            None => true,
        };
        if !retain {
            self.snapshots.remove(&file.id());
        }
    }

    fn remove_current_revision(&mut self, file: FileRef) {
        self.current_revisions.remove(&file.id());
        self.snapshots.remove(&file.id());
    }
}

fn stale_action_file(action: &crate::semantic::action::Action) -> Option<FileRef> {
    match action {
        crate::semantic::action::Action::Read(read) => Some(read.file),
        crate::semantic::action::Action::Write(write) => match &write.target {
            crate::semantic::action::WriteTarget::Create { .. } => None,
            crate::semantic::action::WriteTarget::Overwrite { file, .. } => Some(*file),
        },
        crate::semantic::action::Action::Edit(edit) => Some(edit.file),
        crate::semantic::action::Action::Glob(_)
        | crate::semantic::action::Action::Search(_)
        | crate::semantic::action::Action::Bash(_) => None,
    }
}
