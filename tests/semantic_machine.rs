use std::path::PathBuf;

use harness::semantic::action::{Action, Edit, Finish, FinishStatus, Read, Replacement, RunTests};
use harness::semantic::contract::{ContractViolation, build_contract};
use harness::semantic::knowledge::KnowledgeState;
use harness::semantic::observation::{
    FileRead, Observation, ObservedFile, ObservedTest, StaleAction, TestResult, TestStatus,
    TestsFinished, WorkspaceObserved,
};
use harness::semantic::refs::{FileId, FileRef, Revision, TestId, TestRef, WorkspaceRevision};

fn file(value: u64) -> FileRef {
    FileRef::new(FileId::new(value))
}

fn test(value: u64) -> TestRef {
    TestRef::new(TestId::new(value))
}

fn revision(value: &str) -> Revision {
    Revision::new(value)
}

fn workspace(value: &str) -> WorkspaceRevision {
    WorkspaceRevision::new(value)
}

fn observed(
    workspace_revision: &str,
    files: &[(FileRef, &str, &str)],
    tests: &[(TestRef, &str)],
) -> Observation {
    Observation::WorkspaceObserved(WorkspaceObserved {
        files: files
            .iter()
            .map(|(file, path, revision)| ObservedFile {
                file: *file,
                path: PathBuf::from(path),
                revision: Revision::new(*revision),
            })
            .collect(),
        tests: tests
            .iter()
            .map(|(test, name)| ObservedTest {
                test: *test,
                name: (*name).to_owned(),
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
        &[],
    ));

    let before_read = build_contract(&state);
    assert!(before_read.readable_files().contains(&source));
    assert!(!before_read.editable_files().contains_key(&source));

    state.apply(&Observation::FileRead(FileRead {
        file: source,
        revision: revision("file-1"),
        offset: 1,
        limit: 2_000,
        contents: "def retry():\n    return False\n".to_owned(),
    }));
    let after_read = build_contract(&state);
    let edit_domain = after_read.editable_files().get(&source).unwrap();
    assert_eq!(edit_domain.base_revision(), &revision("file-1"));
    assert!(edit_domain.contents().contains("return False"));

    let valid = Action::Edit(Edit {
        file: source,
        base_revision: revision("file-1"),
        replacements: vec![Replacement {
            search: "return False".to_owned(),
            replacement: "return True".to_owned(),
        }],
        replace_all: false,
    });
    assert_eq!(after_read.validate(&valid), Ok(()));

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
        after_read.validate(&invented_search),
        Err(ContractViolation::EditSearchNotInSnapshot)
    );
}

#[test]
fn external_revision_preserves_history_but_revokes_editability() {
    let source = file(1);
    let mut state = KnowledgeState::new();
    state.apply(&observed(
        "workspace-1",
        &[(source, "src/retry.py", "file-1")],
        &[],
    ));
    state.apply(&Observation::FileRead(FileRead {
        file: source,
        revision: revision("file-1"),
        offset: 1,
        limit: 2_000,
        contents: "old contents".to_owned(),
    }));
    assert!(
        build_contract(&state)
            .editable_files()
            .contains_key(&source)
    );

    state.apply(&observed(
        "workspace-2",
        &[(source, "src/retry.py", "file-2")],
        &[],
    ));
    assert_eq!(state.current_revision(source), Some(&revision("file-2")));
    assert!(state.snapshot(source, &revision("file-1")).is_some());
    assert!(state.fresh_snapshot(source).is_none());
    assert!(
        !build_contract(&state)
            .editable_files()
            .contains_key(&source)
    );
}

#[test]
fn stale_action_updates_current_revision_without_erasing_the_old_snapshot() {
    let source = file(1);
    let mut state = KnowledgeState::new();
    state.apply(&observed(
        "workspace-1",
        &[(source, "src/retry.py", "file-1")],
        &[],
    ));
    state.apply(&Observation::FileRead(FileRead {
        file: source,
        revision: revision("file-1"),
        offset: 1,
        limit: 2_000,
        contents: "old contents".to_owned(),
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
    assert!(state.snapshot(source, &revision("file-1")).is_some());
    assert!(state.fresh_snapshot(source).is_none());
}

#[test]
fn test_and_finish_domains_follow_current_workspace_evidence() {
    let known_test = test(1);
    let unknown_test = test(2);
    let mut state = KnowledgeState::new();
    state.apply(&observed(
        "workspace-1",
        &[],
        &[(known_test, "tests/test_retry.py::test_retry")],
    ));

    let before_run = build_contract(&state);
    assert!(before_run.runnable_tests().contains(&known_test));
    assert!(!before_run.finish_statuses().contains(&FinishStatus::Fixed));
    assert!(matches!(
        before_run.validate(&Action::RunTests(RunTests {
            tests: vec![unknown_test],
        })),
        Err(ContractViolation::UnknownTest { .. })
    ));

    state.apply(&Observation::TestsFinished(TestsFinished {
        results: vec![TestResult {
            test: known_test,
            status: TestStatus::Passed,
            output: "passed".to_owned(),
        }],
        workspace_revision: workspace("workspace-1"),
    }));
    let with_evidence = build_contract(&state);
    assert!(
        with_evidence
            .finish_statuses()
            .contains(&FinishStatus::Fixed)
    );
    assert_eq!(
        with_evidence.validate(&Action::Finish(Finish {
            status: FinishStatus::Fixed,
            summary: "Retry behavior is fixed and tested.".to_owned(),
        })),
        Ok(())
    );

    state.apply(&observed(
        "workspace-2",
        &[],
        &[(known_test, "tests/test_retry.py::test_retry")],
    ));
    let after_mutation = build_contract(&state);
    assert!(
        !after_mutation
            .finish_statuses()
            .contains(&FinishStatus::Fixed)
    );
    assert!(matches!(
        after_mutation.validate(&Action::Finish(Finish {
            status: FinishStatus::Fixed,
            summary: "Done.".to_owned(),
        })),
        Err(ContractViolation::UnavailableFinishStatus {
            status: FinishStatus::Fixed
        })
    ));
}

#[test]
fn passing_results_for_an_undiscovered_test_are_not_finish_evidence() {
    let known_test = test(1);
    let mut state = KnowledgeState::new();
    state.apply(&observed("workspace-1", &[], &[]));
    state.apply(&Observation::TestsFinished(TestsFinished {
        results: vec![TestResult {
            test: known_test,
            status: TestStatus::Passed,
            output: "passed".to_owned(),
        }],
        workspace_revision: workspace("workspace-1"),
    }));

    assert!(!state.has_current_passing_evidence());
    assert!(
        !build_contract(&state)
            .finish_statuses()
            .contains(&FinishStatus::Fixed)
    );
}

#[test]
fn contract_can_hold_large_hidden_reference_domains() {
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
        tests: Vec::new(),
        workspace_revision: workspace("large-workspace"),
    }));

    let contract = build_contract(&state);
    assert_eq!(contract.readable_files().len(), 1_000);
    assert_eq!(
        contract.validate(&Action::Read(Read {
            file: file(999),
            offset: None,
            limit: None,
        })),
        Ok(())
    );
}
