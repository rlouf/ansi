//! Owns the sole reducer boundary from typed observations into known state.

use std::collections::{BTreeMap, BTreeSet};

use crate::observations::{EditRejected, Observation, SearchResult, TestRunResult};
use crate::types::{
    FileId, FileRef, FileSnapshot, KnownFile, KnownTest, Revision, TestId, WorkspaceId,
    WorkspaceRevision,
};

/// Stores facts established by workspace observations and executed actions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KnowledgeState {
    /// Stores the currently observed workspace identity.
    pub workspace_id: Option<WorkspaceId>,
    /// Stores the currently observed workspace root.
    pub root: Option<String>,
    /// Stores the currently observed aggregate revision.
    pub workspace_revision: Option<WorkspaceRevision>,
    /// Stores files currently observed to exist.
    pub files: BTreeMap<FileId, KnownFile>,
    /// Retains file identities and paths across later deletion or renaming observations.
    pub file_catalog: BTreeMap<FileId, KnownFile>,
    /// Stores the current revision of each observed file.
    pub current_revisions: BTreeMap<FileRef, Revision>,
    /// Retains every exact snapshot that the harness has read.
    pub file_snapshots: BTreeMap<(FileRef, Revision), FileSnapshot>,
    /// Stores tests currently discovered by the workspace.
    pub discovered_tests: BTreeMap<TestId, KnownTest>,
    /// Retains typed test evidence with its original workspace revision.
    pub test_runs: Vec<TestRunResult>,
    /// Stores current files allowed by workspace edit policy.
    pub editable_files: BTreeSet<FileRef>,
    /// Retains typed lazy search results.
    pub search_results: Vec<SearchResult>,
}

/// Promotes one typed observation into a new authoritative state.
///
/// The consumed-state API keeps reduction deterministic while allowing the
/// implementation to reuse owned collections.
#[must_use]
pub fn reduce_knowledge(
    mut state: KnowledgeState,
    observation: impl Into<Observation>,
) -> KnowledgeState {
    match observation.into() {
        Observation::WorkspaceObserved(observation) => {
            let changed_workspace = match &state.workspace_id {
                Some(workspace_id) => workspace_id != &observation.workspace_id,
                None => false,
            };
            if changed_workspace {
                state = KnowledgeState::default();
            }
            let mut files = BTreeMap::new();
            let mut current_revisions = BTreeMap::new();
            let mut current_references = BTreeSet::new();
            for observed in observation.files {
                let reference = observed.file.reference;
                current_references.insert(reference);
                current_revisions.insert(reference, observed.revision);
                state
                    .file_catalog
                    .insert(reference.id, observed.file.clone());
                files.insert(reference.id, observed.file);
            }
            let mut editable_files = BTreeSet::new();
            for file in observation.editable_files {
                if current_references.contains(&file) {
                    editable_files.insert(file);
                }
            }
            let mut discovered_tests = BTreeMap::new();
            for test in observation.tests {
                discovered_tests.insert(test.reference.id, test);
            }
            state.workspace_id = Some(observation.workspace_id);
            state.root = Some(observation.root);
            state.workspace_revision = Some(observation.workspace_revision);
            state.files = files;
            state.current_revisions = current_revisions;
            state.editable_files = editable_files;
            state.discovered_tests = discovered_tests;
        }
        Observation::ReadResult(observation) => {
            let snapshot = observation.snapshot;
            state
                .current_revisions
                .insert(snapshot.file, snapshot.revision.clone());
            state
                .file_snapshots
                .insert((snapshot.file, snapshot.revision.clone()), snapshot);
        }
        Observation::SearchResult(observation) => {
            state.search_results.push(observation);
        }
        Observation::EditResult(observation) => {
            state
                .current_revisions
                .insert(observation.file, observation.new_revision);
            state.workspace_revision = Some(observation.workspace_revision);
        }
        Observation::TestRunResult(observation) => {
            state.test_runs.push(observation);
        }
        Observation::StaleRevision(observation) => {
            state.workspace_revision = Some(observation.workspace_revision);
            match observation.actual_revision {
                Some(actual_revision) => {
                    state
                        .current_revisions
                        .insert(observation.file, actual_revision);
                }
                None => {
                    state.current_revisions.remove(&observation.file);
                    state.files.remove(&observation.file.id);
                    state.editable_files.remove(&observation.file);
                }
            }
        }
        Observation::EditRejected(EditRejected {
            file: _file,
            revision: _revision,
            reason: _reason,
        }) => {}
    }
    state
}
