use std::path::PathBuf;

use ansi::semantic::action::{Action, Edit, Read, Replacement};
use ansi::semantic::domain::{AuthorizationError, derive_action_domain};
use ansi::semantic::knowledge::KnowledgeState;
use ansi::semantic::observation::{
    FileRead, Observation, ObservedFile, StaleAction, WorkspaceObserved,
};
use ansi::semantic::refs::{FileId, FileRef, Revision, WorkspaceRevision};

fn file(value: u64) -> FileRef {
    FileRef::new(FileId::new(value))
}

fn revision(value: &str) -> Revision {
    Revision::new(value)
}

fn workspace(value: &str) -> WorkspaceRevision {
    WorkspaceRevision::new(value)
}

fn observed(workspace_revision: &str, files: &[(FileRef, &str, &str)]) -> Observation {
    Observation::WorkspaceObserved(WorkspaceObserved {
        files: files
            .iter()
            .map(|(file, path, revision)| ObservedFile {
                file: *file,
                path: PathBuf::from(path),
                revision: Revision::new(*revision),
            })
            .collect(),
        workspace_revision: workspace(workspace_revision),
    })
}

#[test]
fn read_snapshot_unlocks_only_a_revision_bound_exact_edit() {
    let source = file(1);
    let mut state = KnowledgeState::new();
    state.apply(&observed(
        "workspace-1",
        &[(source, "src/retry.py", "file-1")],
    ));

    let before_read = derive_action_domain(&state);
    assert!(before_read.readable_files().contains(&source));
    assert!(!before_read.editable_files().contains_key(&source));

    state.apply(&Observation::FileRead(FileRead {
        file: source,
        revision: revision("file-1"),
        offset: 1,
        limit: 2_000,
        contents: "def retry():\n    return False\n".into(),
    }));
    let after_read = derive_action_domain(&state);
    let edit_domain = after_read.editable_files().get(&source).unwrap();
    assert_eq!(edit_domain.base_revision(), &revision("file-1"));
    let mut encoded = Vec::new();
    ciborium::into_writer(&after_read, &mut encoded).unwrap();
    assert!(!String::from_utf8_lossy(&encoded).contains("return False"));

    let valid = Action::Edit(Edit {
        file: source,
        base_revision: revision("file-1"),
        replacements: vec![Replacement {
            search: "return False".to_owned(),
            replacement: "return True".to_owned(),
        }],
        replace_all: false,
    });
    assert!(after_read.authorize(&valid, &state).is_ok());

    let invented_search = Action::Edit(Edit {
        file: source,
        base_revision: revision("file-1"),
        replacements: vec![Replacement {
            search: "return Maybe".to_owned(),
            replacement: "return True".to_owned(),
        }],
        replace_all: false,
    });
    assert_eq!(
        after_read.authorize(&invented_search, &state),
        Err(AuthorizationError::EditSearchNotInSnapshot)
    );
}

#[test]
fn external_revision_evicts_the_stale_snapshot_and_revokes_editability() {
    let source = file(1);
    let mut state = KnowledgeState::new();
    state.apply(&observed(
        "workspace-1",
        &[(source, "src/retry.py", "file-1")],
    ));
    state.apply(&Observation::FileRead(FileRead {
        file: source,
        revision: revision("file-1"),
        offset: 1,
        limit: 2_000,
        contents: "old contents".into(),
    }));
    assert!(
        derive_action_domain(&state)
            .editable_files()
            .contains_key(&source)
    );
    let pinned = derive_action_domain(&state);

    state.apply(&observed(
        "workspace-2",
        &[(source, "src/retry.py", "file-2")],
    ));
    assert_eq!(state.current_revision(source), Some(&revision("file-2")));
    assert!(state.fresh_snapshot(source).is_none());
    let stale_edit = Action::Edit(Edit {
        file: source,
        base_revision: revision("file-1"),
        replacements: vec![Replacement {
            search: "old".to_owned(),
            replacement: "new".to_owned(),
        }],
        replace_all: false,
    });
    assert_eq!(
        pinned.authorize(&stale_edit, &state),
        Err(AuthorizationError::UneditableFile { file: source })
    );
    assert!(
        !derive_action_domain(&state)
            .editable_files()
            .contains_key(&source)
    );
}

#[test]
fn stale_action_updates_current_revision_and_evicts_the_old_snapshot() {
    let source = file(1);
    let mut state = KnowledgeState::new();
    state.apply(&observed(
        "workspace-1",
        &[(source, "src/retry.py", "file-1")],
    ));
    state.apply(&Observation::FileRead(FileRead {
        file: source,
        revision: revision("file-1"),
        offset: 1,
        limit: 2_000,
        contents: "old contents".into(),
    }));
    let edit = Action::Edit(Edit {
        file: source,
        base_revision: revision("file-1"),
        replacements: vec![Replacement {
            search: "old".to_owned(),
            replacement: "new".to_owned(),
        }],
        replace_all: false,
    });
    state.apply(&Observation::StaleAction(StaleAction {
        action: edit,
        expected_revision: Some(revision("file-1")),
        actual_revision: Some(revision("file-2")),
        workspace_revision: workspace("workspace-2"),
    }));

    assert_eq!(state.current_revision(source), Some(&revision("file-2")));
    assert!(state.fresh_snapshot(source).is_none());
}

#[test]
fn domain_can_hold_large_hidden_reference_sets() {
    let mut state = KnowledgeState::new();
    let files = (0..1_000)
        .map(|value| {
            (
                file(value),
                format!("src/file_{value}.rs"),
                format!("revision-{value}"),
            )
        })
        .collect::<Vec<_>>();
    state.apply(&Observation::WorkspaceObserved(WorkspaceObserved {
        files: files
            .iter()
            .map(|(file, path, revision)| ObservedFile {
                file: *file,
                path: PathBuf::from(path),
                revision: Revision::new(revision),
            })
            .collect(),
        workspace_revision: workspace("large-workspace"),
    }));

    let domain = derive_action_domain(&state);
    assert_eq!(domain.readable_files().len(), 1_000);
    assert_eq!(
        domain.validate(&Action::Read(Read {
            file: file(999),
            offset: None,
            limit: None,
        })),
        Ok(())
    );
}
