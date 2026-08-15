//! Projects compact model-visible text from richer authoritative knowledge.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::knowledge::KnowledgeState;
use crate::types::WorkspaceRevision;

const REPOSITORY_SUMMARY_LIMIT: usize = 8;
const INSPECTED_FILES_LIMIT: usize = 10;

/// Stores the deliberately lossy projection supplied to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelContext {
    task: String,
    workspace_revision: Option<WorkspaceRevision>,
    repository_summary: Vec<String>,
    inspected_files: Vec<String>,
}

impl ModelContext {
    /// Returns the task text supplied by the caller.
    #[must_use]
    pub fn task(&self) -> &str {
        &self.task
    }

    /// Returns the projected current workspace revision.
    #[must_use]
    pub const fn workspace_revision(&self) -> Option<&WorkspaceRevision> {
        self.workspace_revision.as_ref()
    }

    /// Renders the projection without expanding complete runtime domains.
    #[must_use]
    pub fn render(&self) -> String {
        let mut rendered = String::new();
        writeln!(rendered, "Task:\n{}", self.task).expect("writing to a String cannot fail");
        rendered.push_str("Workspace:\n");
        for entry in &self.repository_summary {
            writeln!(rendered, "{entry}").expect("writing to a String cannot fail");
        }
        if !self.inspected_files.is_empty() {
            rendered.push_str("Already inspected:\n");
            for path in &self.inspected_files {
                writeln!(rendered, "{path}").expect("writing to a String cannot fail");
            }
        }
        rendered
    }
}

/// Projects a concise model context without changing authoritative state.
#[must_use]
pub fn project_context(task: impl Into<String>, knowledge: &KnowledgeState) -> ModelContext {
    let mut repository_summary = BTreeSet::new();
    for file in knowledge.files.values() {
        let path = file.path.as_str();
        if path.contains('/') {
            let top_level = path
                .split('/')
                .next()
                .expect("a non-empty path containing a separator has a first component");
            repository_summary.insert(format!("{top_level}/"));
        } else {
            repository_summary.insert(path.to_owned());
        }
    }

    let mut inspected_files = BTreeSet::new();
    for (file, _) in knowledge.file_snapshots.keys() {
        let Some(known_file) = knowledge.file_catalog.get(&file.id) else {
            continue;
        };
        inspected_files.insert(known_file.path.as_str().to_owned());
    }

    ModelContext {
        task: task.into(),
        workspace_revision: knowledge.workspace_revision.clone(),
        repository_summary: bounded_entries(
            repository_summary,
            REPOSITORY_SUMMARY_LIMIT,
            "workspace entries",
        ),
        inspected_files: bounded_entries(inspected_files, INSPECTED_FILES_LIMIT, "inspected files"),
    }
}

fn bounded_entries(entries: BTreeSet<String>, limit: usize, label: &str) -> Vec<String> {
    let omitted = entries.len().saturating_sub(limit);
    let mut bounded = Vec::new();
    for entry in entries {
        if bounded.len() == limit {
            break;
        }
        bounded.push(entry);
    }
    if omitted > 0 {
        bounded.push(format!("... {omitted} more {label}"));
    }
    bounded
}
