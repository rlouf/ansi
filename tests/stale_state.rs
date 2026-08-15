use std::collections::BTreeMap;

use harness::actions::{Action, Edit, Finish, FinishStatus, Read, RunTests};
use harness::contract::build_action_contract;
use harness::executor::{ExecutionError, Executor};
use harness::knowledge::{KnowledgeState, reduce_knowledge};
use harness::observations::{EditRejectionReason, Observation, TestStatus, WorkspaceObserved};
use harness::types::{FileRef, Revision};
use harness::workspace::{InMemoryWorkspace, Workspace};

fn in_memory_workspace() -> InMemoryWorkspace {
    InMemoryWorkspace::new(
        BTreeMap::from([(
            String::from("src/retry.rs"),
            String::from("attempts = 1\nsecond_attempts = attempts\n"),
        )]),
        BTreeMap::from([(String::from("tests/retry.rs::retry_passes"), true)]),
    )
}

fn observe(workspace: &mut impl Workspace) -> WorkspaceObserved {
    workspace
        .observe()
        .expect("the in-memory workspace observation should succeed")
}

fn revision_for(observation: &WorkspaceObserved, file: FileRef) -> Revision {
    for observed in &observation.files {
        if observed.file.reference == file {
            return observed.revision.clone();
        }
    }
    panic!("the observed workspace should contain the file reference")
}

#[test]
fn executor_dispatches_read_as_a_typed_observation() {
    let mut workspace = in_memory_workspace();
    let file = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let executor = Executor::new();

    let observation = executor
        .execute(&mut workspace, Action::Read(Read::new(file)))
        .expect("reading a seeded file should execute");
    let Observation::ReadResult(result) = observation else {
        panic!("read dispatch should preserve the typed read result")
    };

    assert_eq!(result.snapshot.file, file);
    assert_eq!(
        result.snapshot.content,
        "attempts = 1\nsecond_attempts = attempts\n"
    );
}

#[test]
fn executor_rejects_an_edit_when_the_world_changes_after_contract_build() {
    let mut workspace = in_memory_workspace();
    let file = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let executor = Executor::new();
    let mut state = reduce_knowledge(
        KnowledgeState::default(),
        Observation::WorkspaceObserved(observe(&mut workspace)),
    );
    let observation = executor
        .execute(&mut workspace, Action::Read(Read::new(file)))
        .expect("reading a seeded file should execute");
    let Observation::ReadResult(result) = &observation else {
        panic!("read dispatch should preserve the typed read result")
    };
    let expected_revision = result.snapshot.revision.clone();
    state = reduce_knowledge(state, observation);
    let action = Action::Edit(Edit::new(
        file,
        expected_revision.clone(),
        "attempts = 1",
        "attempts = 3",
    ));

    assert!(build_action_contract(&state).allows(&action));

    let externally_changed = "attempts = 2\nsecond_attempts = attempts\n";
    workspace
        .external_mutate(file, externally_changed)
        .expect("an external actor should be able to mutate the seeded file");
    let changed_world = observe(&mut workspace);
    let actual_revision = revision_for(&changed_world, file);
    let changed_workspace_revision = changed_world.workspace_revision;

    let observation = executor
        .execute(&mut workspace, action)
        .expect("a stale edit should be represented as a typed observation");
    let Observation::StaleRevision(result) = observation else {
        panic!("the executor should reject an edit against a stale revision")
    };

    assert_eq!(result.file, file);
    assert_eq!(result.expected_revision, expected_revision);
    assert_eq!(result.actual_revision, Some(actual_revision.clone()));
    assert_eq!(result.workspace_revision, changed_workspace_revision);
    assert_eq!(
        workspace
            .current_revision(file)
            .expect("the current revision lookup should succeed"),
        Some(actual_revision)
    );
    assert_eq!(
        workspace
            .read(file)
            .expect("the externally changed file should remain readable")
            .snapshot
            .content,
        externally_changed
    );
}

#[test]
fn executor_returns_typed_rejections_for_invalid_edit_searches() {
    let mut workspace = in_memory_workspace();
    let file = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let revision = workspace
        .current_revision(file)
        .expect("the current revision lookup should succeed")
        .expect("the seeded source file should have a revision");
    let executor = Executor::new();
    let cases = [
        ("", EditRejectionReason::EmptySearch),
        ("missing", EditRejectionReason::SearchNotFound),
        ("attempts", EditRejectionReason::AmbiguousSearch),
    ];

    for (search, expected_reason) in cases {
        let action = Action::Edit(Edit::new(file, revision.clone(), search, "replacement"));
        let observation = executor
            .execute(&mut workspace, action)
            .expect("invalid edit search should be represented as a typed observation");
        let Observation::EditRejected(result) = observation else {
            panic!("invalid edit search should be rejected without a side effect")
        };

        assert_eq!(result.file, file);
        assert_eq!(result.revision, revision);
        assert_eq!(result.reason, expected_reason);
    }

    assert_eq!(
        workspace
            .read(file)
            .expect("rejected edits should leave the file readable")
            .snapshot
            .content,
        "attempts = 1\nsecond_attempts = attempts\n"
    );
}

#[test]
fn executor_dispatches_test_runs_as_typed_observations() {
    let mut workspace = in_memory_workspace();
    let test = workspace
        .test_ref("tests/retry.rs::retry_passes")
        .expect("the seeded test should have a reference");
    let workspace_revision = observe(&mut workspace).workspace_revision;
    let executor = Executor::new();

    let observation = executor
        .execute(&mut workspace, Action::RunTests(RunTests::new(vec![test])))
        .expect("a seeded test should execute");
    let Observation::TestRunResult(result) = observation else {
        panic!("test dispatch should preserve the typed test result")
    };

    assert_eq!(result.workspace_revision, workspace_revision);
    assert_eq!(result.outcomes.len(), 1);
    assert_eq!(result.outcomes[0].test, test);
    assert_eq!(result.outcomes[0].status, TestStatus::Passed);
    assert!(result.passed());
}

#[test]
fn executor_rejects_finish_because_the_harness_owns_completion() {
    let mut workspace = in_memory_workspace();
    let executor = Executor::new();
    let action = Action::Finish(Finish::new(
        FinishStatus::Blocked,
        "No valid implementation path remains.",
    ));

    let error = executor
        .execute(&mut workspace, action)
        .expect_err("finish must not cross the executor side-effect boundary");

    assert_eq!(error, ExecutionError::FinishHandledByHarness);
}
