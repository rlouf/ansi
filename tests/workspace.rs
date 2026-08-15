use std::collections::BTreeMap;

use harness::actions::Edit;
use harness::observations::{TestStatus, WorkspaceObserved};
use harness::types::{FileRef, Revision};
use harness::workspace::{EditExecutionResult, InMemoryWorkspace, Workspace};

fn in_memory_workspace() -> InMemoryWorkspace {
    InMemoryWorkspace::new(
        BTreeMap::from([
            (
                String::from("src/retry.rs"),
                String::from("pub fn retry() {\n    attempt();\n}\n"),
            ),
            (
                String::from("tests/retry.rs"),
                String::from("fn retry_passes() {}\nfn retry_fails() {}\n"),
            ),
        ]),
        BTreeMap::from([
            (String::from("tests/retry.rs::retry_fails"), false),
            (String::from("tests/retry.rs::retry_passes"), true),
        ]),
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
fn ambient_observation_exposes_inventory_revisions_and_tests_without_reads() {
    let mut workspace = in_memory_workspace();
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let tests_file = workspace
        .file_ref("tests/retry.rs")
        .expect("the seeded test file should have a reference");
    let passing_test = workspace
        .test_ref("tests/retry.rs::retry_passes")
        .expect("the seeded passing test should have a reference");
    let failing_test = workspace
        .test_ref("tests/retry.rs::retry_fails")
        .expect("the seeded failing test should have a reference");

    let observation = observe(&mut workspace);

    assert_eq!(observation.files.len(), 2);
    assert_eq!(observation.editable_files, vec![source, tests_file]);
    assert_eq!(observation.tests.len(), 2);
    assert_eq!(observation.tests[0].reference, failing_test);
    assert_eq!(observation.tests[1].reference, passing_test);
    assert_eq!(
        revision_for(&observation, source),
        workspace
            .current_revision(source)
            .expect("the revision lookup should succeed")
            .expect("the observed source file should have a current revision")
    );
    assert_eq!(
        revision_for(&observation, tests_file),
        workspace
            .current_revision(tests_file)
            .expect("the revision lookup should succeed")
            .expect("the observed test file should have a current revision")
    );
}

#[test]
fn file_and_test_references_remain_stable_across_observations() {
    let mut workspace = in_memory_workspace();
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let test = workspace
        .test_ref("tests/retry.rs::retry_passes")
        .expect("the seeded test should have a reference");

    let first = observe(&mut workspace);
    let second = observe(&mut workspace);

    assert_eq!(
        workspace
            .file_ref("src/retry.rs")
            .expect("the source reference should remain available"),
        source
    );
    assert_eq!(
        workspace
            .test_ref("tests/retry.rs::retry_passes")
            .expect("the test reference should remain available"),
        test
    );
    assert_eq!(first.files, second.files);
    assert_eq!(first.tests, second.tests);
}

#[test]
fn read_lazily_returns_the_exact_observed_snapshot() {
    let mut workspace = in_memory_workspace();
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let observation = observe(&mut workspace);

    let result = workspace
        .read(source)
        .expect("reading a seeded file should succeed");

    assert_eq!(result.snapshot.file, source);
    assert_eq!(result.snapshot.revision, revision_for(&observation, source));
    assert_eq!(
        result.snapshot.content,
        "pub fn retry() {\n    attempt();\n}\n"
    );
}

#[test]
fn literal_search_returns_typed_matches_at_their_exact_revisions() {
    let mut workspace = in_memory_workspace();
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let observation = observe(&mut workspace);

    let result = workspace
        .search("retry() {")
        .expect("literal search should succeed");

    assert_eq!(result.query, "retry() {");
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].file, source);
    assert_eq!(
        result.matches[0].revision,
        revision_for(&observation, source)
    );
    assert_eq!(result.matches[0].line_number, 1);
    assert_eq!(result.matches[0].line, "pub fn retry() {");
}

#[test]
fn exact_revision_edit_returns_typed_revision_and_workspace_changes() {
    let mut workspace = in_memory_workspace();
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let before = observe(&mut workspace);
    let revision = revision_for(&before, source);

    let result = workspace
        .apply_edit(Edit::new(
            source,
            revision.clone(),
            "attempt();",
            "attempt_with_backoff();",
        ))
        .expect("the in-memory edit should execute");
    let EditExecutionResult::Applied(result) = result else {
        panic!("an exact unique replacement should be applied")
    };
    let after = observe(&mut workspace);

    assert_eq!(result.file, source);
    assert_eq!(result.previous_revision, revision);
    assert_ne!(result.new_revision, result.previous_revision);
    assert_eq!(result.new_revision, revision_for(&after, source));
    assert_eq!(result.workspace_revision, after.workspace_revision);
    assert_ne!(after.workspace_revision, before.workspace_revision);
    assert_eq!(
        workspace
            .read(source)
            .expect("the edited file should remain readable")
            .snapshot
            .content,
        "pub fn retry() {\n    attempt_with_backoff();\n}\n"
    );
}

#[test]
fn seeded_test_outcomes_are_typed_and_scoped_to_the_current_workspace_revision() {
    let mut workspace = in_memory_workspace();
    let passing_test = workspace
        .test_ref("tests/retry.rs::retry_passes")
        .expect("the seeded passing test should have a reference");
    let failing_test = workspace
        .test_ref("tests/retry.rs::retry_fails")
        .expect("the seeded failing test should have a reference");
    let observation = observe(&mut workspace);

    let result = workspace
        .run_tests(&[passing_test, failing_test])
        .expect("seeded tests should run in memory");

    assert_eq!(result.outcomes.len(), 2);
    assert_eq!(result.outcomes[0].test, passing_test);
    assert_eq!(result.outcomes[0].status, TestStatus::Passed);
    assert_eq!(result.outcomes[1].test, failing_test);
    assert_eq!(result.outcomes[1].status, TestStatus::Failed);
    assert_eq!(result.workspace_revision, observation.workspace_revision);
    assert!(!result.passed());
}

#[test]
fn external_mutation_changes_revisions_without_changing_the_file_reference() {
    let mut workspace = in_memory_workspace();
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let before = observe(&mut workspace);
    let revision = revision_for(&before, source);

    workspace
        .external_mutate(source, "pub fn retry() {\n    external_attempt();\n}\n")
        .expect("an external mutation of a seeded file should succeed");

    let after = observe(&mut workspace);
    let snapshot = workspace
        .read(source)
        .expect("the externally changed file should remain readable")
        .snapshot;

    assert_eq!(
        workspace
            .file_ref("src/retry.rs")
            .expect("the source reference should remain available"),
        source
    );
    assert_ne!(revision_for(&after, source), revision);
    assert_ne!(after.workspace_revision, before.workspace_revision);
    assert_eq!(snapshot.file, source);
    assert_eq!(snapshot.revision, revision_for(&after, source));
    assert_eq!(
        snapshot.content,
        "pub fn retry() {\n    external_attempt();\n}\n"
    );
}
