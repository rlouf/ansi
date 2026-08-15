//! Derives the exact semantic action space from authoritative knowledge.

use std::collections::BTreeMap;

use crate::actions::{Action, FinishStatus};
use crate::knowledge::KnowledgeState;
use crate::types::{FileRef, FileSnapshot, RelativePath, Revision, TestRef};

/// Refines an edit to the only currently valid revision and search source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditFileDomain {
    /// Stores the exact revision against which edits may be generated.
    pub revision: Revision,
    /// Stores the authoritative content from which search values are derived.
    pub snapshot: FileSnapshot,
}

/// Describes the semantic actions and runtime-refined values valid for one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionContract {
    /// Stores every current file reference that a read may select.
    pub readable_files: Vec<FileRef>,
    /// Stores the authoritative model-facing path for every readable file.
    pub readable_file_labels: BTreeMap<FileRef, RelativePath>,
    /// Stores current read snapshots that an edit may select.
    pub editable_files: BTreeMap<FileRef, EditFileDomain>,
    /// Stores every discovered test reference that a test run may select.
    pub runnable_tests: Vec<TestRef>,
    /// Stores the authoritative model-facing name for every runnable test.
    pub runnable_test_labels: BTreeMap<TestRef, String>,
    /// Stores explicit completion statuses supported by current evidence policy.
    pub finish_statuses: Vec<FinishStatus>,
    /// Reports whether lazy non-empty searches are currently supported.
    pub can_search: bool,
}

impl ActionContract {
    /// Returns every file in the current read runtime domain.
    #[must_use]
    pub fn readable_files(&self) -> &[FileRef] {
        &self.readable_files
    }

    /// Validates one typed action against all current runtime refinements.
    #[must_use]
    pub fn allows(&self, action: &Action) -> bool {
        match action {
            Action::Read(read) => self.readable_files.contains(&read.file),
            Action::Search(search) => self.can_search && !search.query.is_empty(),
            Action::Edit(edit) => {
                let Some(domain) = self.editable_files.get(&edit.file) else {
                    return false;
                };
                if edit.base_revision != domain.revision || edit.search.is_empty() {
                    return false;
                }
                unique_substring(&domain.snapshot.content, &edit.search)
            }
            Action::RunTests(run) => {
                if run.tests.is_empty() {
                    return false;
                }
                for test in &run.tests {
                    if !self.runnable_tests.contains(test) {
                        return false;
                    }
                }
                true
            }
            Action::Finish(finish) => self.finish_statuses.contains(&finish.status),
        }
    }
}

/// Derives one turn's semantic action contract from authoritative knowledge.
#[must_use]
pub fn build_action_contract(knowledge: &KnowledgeState) -> ActionContract {
    let mut readable = Vec::new();
    for file in knowledge.files.values() {
        readable.push(file);
    }
    readable.sort_by(|left, right| left.path.cmp(&right.path));
    let mut readable_files = Vec::new();
    let mut readable_file_labels = BTreeMap::new();
    for file in readable {
        readable_files.push(file.reference);
        readable_file_labels.insert(file.reference, file.path.clone());
    }

    let mut editable_files = BTreeMap::new();
    for file in &knowledge.editable_files {
        let Some(current_revision) = knowledge.current_revisions.get(file) else {
            continue;
        };
        let key = (*file, current_revision.clone());
        let Some(snapshot) = knowledge.file_snapshots.get(&key) else {
            continue;
        };
        editable_files.insert(
            *file,
            EditFileDomain {
                revision: current_revision.clone(),
                snapshot: snapshot.clone(),
            },
        );
    }

    let mut runnable = Vec::new();
    for test in knowledge.discovered_tests.values() {
        runnable.push(test);
    }
    runnable.sort_by(|left, right| left.name.cmp(&right.name));
    let mut runnable_tests = Vec::new();
    let mut runnable_test_labels = BTreeMap::new();
    for test in runnable {
        runnable_tests.push(test.reference);
        runnable_test_labels.insert(test.reference, test.name.clone());
    }

    let mut finish_statuses = vec![FinishStatus::NoChangeRequired, FinishStatus::Blocked];
    let passing_current_evidence = knowledge.test_runs.iter().any(|run| {
        knowledge.workspace_revision.as_ref() == Some(&run.workspace_revision) && run.passed()
    });
    if passing_current_evidence {
        finish_statuses.insert(0, FinishStatus::Fixed);
    }

    ActionContract {
        readable_files,
        readable_file_labels,
        editable_files,
        runnable_tests,
        runnable_test_labels,
        finish_statuses,
        can_search: !knowledge.files.is_empty(),
    }
}

fn unique_substring(content: &str, search: &str) -> bool {
    let content = content.as_bytes();
    let search = search.as_bytes();
    if search.is_empty() || search.len() > content.len() {
        return false;
    }
    let mut occurrences = 0;
    for candidate in content.windows(search.len()) {
        if candidate == search {
            occurrences += 1;
            if occurrences > 1 {
                return false;
            }
        }
    }
    occurrences == 1
}
