use std::path::{Path, PathBuf};

use ansi::semantic::action::{
    Action, Bash, Edit, Glob, Read, Replacement, Search, SearchOutput, Write, WriteTarget,
};
use ansi::semantic::domain::{AuthorizationError, derive_action_domain};
use ansi::semantic::knowledge::KnowledgeState;
use ansi::semantic::observation::{
    FileRead, FileWritten, FilesFound, Observation, ObservedFile, SearchCompleted,
    WorkspaceObserved,
};
use ansi::semantic::refs::{
    FileId, FileRef, Revision, WorkspacePath, WorkspacePathError, WorkspaceRevision,
};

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
fn derived_domains_have_no_unconditional_action_availability_state() {
    let domain = derive_action_domain(&KnowledgeState::new());
    let value = serde_json::to_value(&domain).unwrap();
    for field in [
        "search_available",
        "glob_available",
        "create_available",
        "bash_available",
    ] {
        assert!(value.get(field).is_none(), "domain retained {field}");
    }
    assert_eq!(
        domain.validate(&Action::Search(Search {
            pattern: String::new(),
            path: None,
            glob: None,
            output: SearchOutput::Content,
            before: 0,
            after: 0,
            case_insensitive: false,
            file_type: None,
            head_limit: None,
            offset: 0,
            multiline: false,
        })),
        Err(AuthorizationError::EmptySearchQuery)
    );
    assert_eq!(
        domain.validate(&Action::Glob(Glob {
            pattern: String::new(),
            path: None,
        })),
        Err(AuthorizationError::EmptyGlobPattern)
    );
    assert_eq!(
        domain.validate(&Action::Bash(Bash {
            command: String::new(),
            timeout_millis: None,
        })),
        Err(AuthorizationError::EmptyCommand)
    );
    assert!(
        domain
            .validate(&Action::Write(Write {
                target: WriteTarget::Create {
                    path: WorkspacePath::new("new.txt").unwrap(),
                },
                content: String::new(),
            }))
            .is_ok()
    );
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
    assert!(after_read.authorize(valid, &state).is_ok());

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
        after_read.authorize(invented_search, &state),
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
        pinned.authorize(stale_edit, &state),
        Err(AuthorizationError::UneditableFile { file: source })
    );
    assert!(
        !derive_action_domain(&state)
            .editable_files()
            .contains_key(&source)
    );
}

#[test]
fn external_revision_revokes_a_pinned_overwrite() {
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
    let pinned = derive_action_domain(&state);

    state.apply(&observed(
        "workspace-2",
        &[(source, "src/retry.py", "file-2")],
    ));
    let stale_overwrite = Action::Write(Write {
        target: WriteTarget::Overwrite {
            file: source,
            base_revision: revision("file-1"),
        },
        content: "new contents".to_owned(),
    });

    assert_eq!(
        pinned.authorize(stale_overwrite, &state),
        Err(AuthorizationError::UneditableFile { file: source })
    );
}

#[test]
fn primary_observations_update_files_without_advancing_the_workspace_revision() {
    let existing = file(1);
    let created = file(2);
    let found = file(3);
    let searched = file(4);
    let mut state = KnowledgeState::new();
    state.apply(&observed(
        "workspace-1",
        &[(existing, "existing.txt", "existing-1")],
    ));

    state.apply(&Observation::FileWritten(FileWritten {
        file: created,
        path: PathBuf::from("created.txt"),
        previous_revision: None,
        revision: revision("created-1"),
        contents: "created".into(),
    }));
    state.apply(&Observation::FilesFound(FilesFound {
        pattern: "*.rs".to_owned(),
        files: vec![ObservedFile {
            file: found,
            path: PathBuf::from("found.rs"),
            revision: revision("found-1"),
        }],
        truncated: false,
    }));
    state.apply(&Observation::SearchCompleted(SearchCompleted {
        query: "needle".to_owned(),
        output: SearchOutput::FilesWithMatches,
        files: vec![ObservedFile {
            file: searched,
            path: PathBuf::from("searched.rs"),
            revision: revision("searched-1"),
        }],
        matches: Vec::new(),
        truncated: false,
    }));

    assert_eq!(state.workspace_revision(), Some(&workspace("workspace-1")));
    for path in ["existing.txt", "created.txt", "found.rs", "searched.rs"] {
        assert!(
            state
                .files()
                .values()
                .any(|known| known.is_present() && known.path() == Path::new(path))
        );
    }
    assert_eq!(state.fresh_snapshot(created).unwrap().contents(), "created");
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

#[test]
fn workspace_paths_reject_escapes_before_reaching_the_domain() {
    let cases = [
        ("", WorkspacePathError::Empty),
        ("/etc/passwd", WorkspacePathError::Absolute),
        ("../escape.txt", WorkspacePathError::ParentDirectory),
        ("src/../escape.txt", WorkspacePathError::ParentDirectory),
        ("./src/lib.rs", WorkspacePathError::CurrentDirectory),
        ("src//lib.rs", WorkspacePathError::NotNormalized),
        ("src/lib.rs/", WorkspacePathError::NotNormalized),
        ("src/\0lib.rs", WorkspacePathError::ContainsNul),
    ];
    for (candidate, expected) in cases {
        assert_eq!(
            WorkspacePath::new(candidate).unwrap_err(),
            expected,
            "{candidate:?}"
        );
    }
}

#[test]
fn deserialized_actions_cannot_carry_unnormalized_paths() {
    let create = serde_json::json!({
        "kind": "write",
        "action": {
            "target": { "kind": "create", "path": "../escape.txt" },
            "content": "",
        },
    });
    assert!(serde_json::from_value::<Action>(create).is_err());
    let glob = serde_json::json!({
        "kind": "glob",
        "action": { "pattern": "*.rs", "path": "/" },
    });
    assert!(serde_json::from_value::<Action>(glob).is_err());
    let search = serde_json::json!({
        "kind": "search",
        "action": {
            "pattern": "needle",
            "path": "src//nested",
            "glob": null,
            "output": "content",
            "before": 0,
            "after": 0,
            "case_insensitive": false,
            "file_type": null,
            "head_limit": null,
            "offset": 0,
            "multiline": false,
        },
    });
    assert!(serde_json::from_value::<Action>(search).is_err());

    let accepted = serde_json::json!({
        "kind": "glob",
        "action": { "pattern": "*.rs", "path": "src/nested" },
    });
    let Action::Glob(glob) = serde_json::from_value::<Action>(accepted).unwrap() else {
        panic!("expected a glob action");
    };
    assert_eq!(glob.path.unwrap().as_path(), Path::new("src/nested"));
}
