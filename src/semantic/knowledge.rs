//! Authoritative accumulated knowledge derived only from typed observations.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::observation::{
    CommandFinished, EditApplied, FileRead, FileWritten, FilesFound, Observation, ObservedFile,
    ObservedTest, SearchCompleted, TestStatus, TestsFinished, WorkspaceObserved,
};
use crate::refs::{FileId, FileRef, Revision, TestId, TestRef, WorkspaceRevision};

/// Current and historical metadata known about one file identity.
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

/// Complete contents known for one immutable file revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSnapshot {
    file: FileRef,
    revision: Revision,
    contents: String,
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

/// Current and historical metadata known about one test identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownTest {
    reference: TestRef,
    name: String,
    present: bool,
}

impl KnownTest {
    /// Returns the opaque test reference.
    #[must_use]
    pub const fn reference(&self) -> TestRef {
        self.reference
    }

    /// Returns the last discovered test name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns whether the test was present in the latest workspace observation.
    #[must_use]
    pub const fn is_present(&self) -> bool {
        self.present
    }
}

/// Authoritative runtime state accumulated from world observations.
///
/// Historical snapshots and test runs remain available after the workspace
/// advances, but freshness and evidence are always evaluated against current
/// revisions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeState {
    files: HashMap<FileId, KnownFile>,
    current_revisions: HashMap<FileId, Revision>,
    snapshots: HashMap<FileId, BTreeMap<Revision, FileSnapshot>>,
    tests: HashMap<TestId, KnownTest>,
    test_runs: Vec<TestsFinished>,
    searches: Vec<SearchCompleted>,
    file_queries: Vec<FilesFound>,
    commands: Vec<CommandFinished>,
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
                self.file_queries.push(files.clone());
            }
            Observation::SearchCompleted(search) => {
                self.workspace_revision = Some(search.workspace_revision.clone());
                self.searches.push(search.clone());
            }
            Observation::EditApplied(edit) => self.apply_edit(edit),
            Observation::TestsFinished(run) => {
                self.workspace_revision = Some(run.workspace_revision.clone());
                self.test_runs.push(run.clone());
            }
            Observation::CommandFinished(command) => {
                self.workspace_revision = Some(command.workspace_revision.clone());
                self.commands.push(command.clone());
            }
            Observation::StaleAction(stale) => {
                self.workspace_revision = Some(stale.workspace_revision.clone());
                if let (Some(file), Some(actual)) =
                    (stale_action_file(&stale.action), &stale.actual_revision)
                {
                    self.current_revisions.insert(file.id(), actual.clone());
                }
            }
            Observation::ActionRejected(rejected) => {
                self.workspace_revision = Some(rejected.workspace_revision.clone());
                if let (Some(file), Some(current)) = (
                    stale_action_file(&rejected.action),
                    &rejected.current_revision,
                ) {
                    self.current_revisions.insert(file.id(), current.clone());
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

    /// Returns all current and historical known tests.
    #[must_use]
    pub const fn tests(&self) -> &HashMap<TestId, KnownTest> {
        &self.tests
    }

    /// Returns the current observed revision of one file.
    #[must_use]
    pub fn current_revision(&self, file: FileRef) -> Option<&Revision> {
        self.current_revisions.get(&file.id())
    }

    /// Returns one historical snapshot by exact revision.
    #[must_use]
    pub fn snapshot(&self, file: FileRef, revision: &Revision) -> Option<&FileSnapshot> {
        self.snapshots.get(&file.id())?.get(revision)
    }

    /// Returns the snapshot that is both read and still current.
    #[must_use]
    pub fn fresh_snapshot(&self, file: FileRef) -> Option<&FileSnapshot> {
        let known = self.files.get(&file.id())?;
        if !known.present {
            return None;
        }
        let revision = self.current_revisions.get(&file.id())?;
        self.snapshot(file, revision)
    }

    /// Returns historical revision-scoped test runs.
    #[must_use]
    pub fn test_runs(&self) -> &[TestsFinished] {
        &self.test_runs
    }

    /// Returns historical structured search results.
    #[must_use]
    pub fn searches(&self) -> &[SearchCompleted] {
        &self.searches
    }

    /// Returns historical structured glob results.
    #[must_use]
    pub fn file_queries(&self) -> &[FilesFound] {
        &self.file_queries
    }

    /// Returns historical general-command results.
    #[must_use]
    pub fn commands(&self) -> &[CommandFinished] {
        &self.commands
    }

    /// Returns whether passing evidence covers the current workspace revision.
    #[must_use]
    pub fn has_current_passing_evidence(&self) -> bool {
        let Some(current) = &self.workspace_revision else {
            return false;
        };
        self.test_runs.iter().rev().any(|run| {
            &run.workspace_revision == current
                && !run.results.is_empty()
                && run.results.iter().all(|result| {
                    result.status == TestStatus::Passed
                        && self
                            .tests
                            .get(&result.test.id())
                            .is_some_and(KnownTest::is_present)
                })
        })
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

        for known in self.tests.values_mut() {
            known.present = false;
        }
        for test in &observed.tests {
            self.upsert_test(test);
        }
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
        self.current_revisions
            .insert(observed.file.id(), observed.revision.clone());
    }

    fn upsert_test(&mut self, observed: &ObservedTest) {
        self.tests.insert(
            observed.test.id(),
            KnownTest {
                reference: observed.test,
                name: observed.name.clone(),
                present: true,
            },
        );
    }

    fn apply_file_read(&mut self, read: &FileRead) {
        self.current_revisions
            .insert(read.file.id(), read.revision.clone());
        self.snapshots.entry(read.file.id()).or_default().insert(
            read.revision.clone(),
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
        self.snapshots.entry(edit.file.id()).or_default().insert(
            edit.revision.clone(),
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
        self.snapshots.entry(write.file.id()).or_default().insert(
            write.revision.clone(),
            FileSnapshot {
                file: write.file,
                revision: write.revision.clone(),
                contents: write.contents.clone(),
            },
        );
        self.workspace_revision = Some(write.workspace_revision.clone());
    }
}

fn stale_action_file(action: &crate::action::Action) -> Option<FileRef> {
    match action {
        crate::action::Action::Read(read) => Some(read.file),
        crate::action::Action::Write(write) => match &write.target {
            crate::action::WriteTarget::Create { .. } => None,
            crate::action::WriteTarget::Overwrite { file, .. } => Some(*file),
        },
        crate::action::Action::Edit(edit) => Some(edit.file),
        crate::action::Action::Glob(_)
        | crate::action::Action::Search(_)
        | crate::action::Action::RunTests(_)
        | crate::action::Action::Bash(_)
        | crate::action::Action::Finish(_) => None,
    }
}
