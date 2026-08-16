use std::collections::{BTreeMap, BTreeSet};

use harness::knowledge::{KnowledgeState, reduce_knowledge};
use harness::observations::{
    EditResult, Observation, ObservedFile, ReadResult, TestOutcome, TestRunResult, TestStatus,
    WorkspaceObserved,
};
use harness::types::{
    FileId, FileRef, FileSnapshot, KnownFile, KnownTest, RelativePath, Revision, TestId, TestRef,
    WorkspaceId, WorkspaceRevision,
};

fn file(id: u64, path: &str) -> KnownFile {
    KnownFile {
        reference: FileRef::new(FileId::new(id)),
        path: RelativePath::new(path),
    }
}

fn test(id: u64, name: &str) -> KnownTest {
    KnownTest {
        reference: TestRef::new(TestId::new(id)),
        name: name.to_owned(),
    }
}

fn workspace_observed(
    revision: &str,
    files: Vec<ObservedFile>,
    editable_files: Vec<FileRef>,
    tests: Vec<KnownTest>,
) -> Observation {
    Observation::WorkspaceObserved(WorkspaceObserved {
        workspace_id: WorkspaceId::new("workspace_1"),
        root: "/workspace".into(),
        workspace_revision: WorkspaceRevision::new(revision),
        files,
        editable_files,
        tests,
    })
}

#[test]
fn file_references_preserve_typed_opaque_identity() {
    let first = FileRef::new(FileId::new(7));
    let same = FileRef::new(FileId::new(7));
    let different = FileRef::new(FileId::new(8));

    let references = BTreeSet::from([first, same, different]);

    assert_eq!(references, BTreeSet::from([first, different]));
    assert_eq!(serde_json::to_string(&first).unwrap(), r#""file_7""#);
    assert!(serde_json::from_str::<TestRef>(r#""file_7""#).is_err());
}

#[test]
fn workspace_observation_establishes_typed_current_knowledge() {
    let source = file(1, "src/retry.rs");
    let tests_file = file(2, "tests/retry.rs");
    let retry_test = test(1, "retry::retries_transient_failure");
    let source_ref = source.reference;
    let tests_file_ref = tests_file.reference;
    let revision_3 = Revision::new("3");
    let revision_1 = Revision::new("1");

    let state = reduce_knowledge(
        KnowledgeState::default(),
        workspace_observed(
            "workspace_revision_4",
            vec![
                ObservedFile {
                    file: source.clone(),
                    revision: revision_3.clone(),
                },
                ObservedFile {
                    file: tests_file.clone(),
                    revision: revision_1.clone(),
                },
            ],
            vec![source_ref],
            vec![retry_test.clone()],
        ),
    );

    assert_eq!(
        state.files,
        BTreeMap::from([(FileId::new(1), source), (FileId::new(2), tests_file)])
    );
    assert_eq!(
        state.current_revisions,
        BTreeMap::from([(source_ref, revision_3), (tests_file_ref, revision_1),])
    );
    assert_eq!(state.editable_files, BTreeSet::from([source_ref]));
    assert_eq!(
        state.discovered_tests,
        BTreeMap::from([(TestId::new(1), retry_test)])
    );
    assert_eq!(
        state.workspace_revision,
        Some(WorkspaceRevision::new("workspace_revision_4"))
    );
    assert!(state.file_snapshots.is_empty());
    assert!(state.test_runs.is_empty());
}

#[test]
fn historical_snapshot_survives_a_later_workspace_revision() {
    let source = file(1, "src/retry.rs");
    let source_ref = source.reference;
    let revision_1 = Revision::new("1");
    let revision_2 = Revision::new("2");
    let snapshot = FileSnapshot {
        file: source_ref,
        revision: revision_1.clone(),
        content: "const RETRIES: usize = 1;\n".to_owned(),
    };
    let state = reduce_knowledge(
        KnowledgeState::default(),
        workspace_observed(
            "workspace_revision_1",
            vec![ObservedFile {
                file: source.clone(),
                revision: revision_1.clone(),
            }],
            vec![source_ref],
            Vec::new(),
        ),
    );
    let state = reduce_knowledge(
        state,
        Observation::ReadResult(ReadResult {
            snapshot: snapshot.clone(),
        }),
    );

    let state = reduce_knowledge(
        state,
        workspace_observed(
            "workspace_revision_2",
            vec![ObservedFile {
                file: source,
                revision: revision_2.clone(),
            }],
            vec![source_ref],
            Vec::new(),
        ),
    );

    assert_eq!(state.current_revisions.get(&source_ref), Some(&revision_2));
    assert_eq!(
        state.file_snapshots.get(&(source_ref, revision_1)),
        Some(&snapshot)
    );
}

#[test]
fn edit_result_updates_only_current_revision_and_workspace_revision() {
    let source = file(1, "src/retry.rs");
    let source_ref = source.reference;
    let revision_1 = Revision::new("1");
    let revision_2 = Revision::new("2");
    let snapshot = FileSnapshot {
        file: source_ref,
        revision: revision_1.clone(),
        content: "const RETRIES: usize = 1;\n".to_owned(),
    };
    let state = reduce_knowledge(
        KnowledgeState::default(),
        Observation::ReadResult(ReadResult {
            snapshot: snapshot.clone(),
        }),
    );

    let state = reduce_knowledge(
        state,
        Observation::EditResult(EditResult {
            file: source_ref,
            previous_revision: revision_1.clone(),
            new_revision: revision_2.clone(),
            workspace_revision: WorkspaceRevision::new("workspace_revision_2"),
        }),
    );

    assert_eq!(state.current_revisions.get(&source_ref), Some(&revision_2));
    assert_eq!(
        state.workspace_revision,
        Some(WorkspaceRevision::new("workspace_revision_2"))
    );
    assert_eq!(
        state.file_snapshots.get(&(source_ref, revision_1)),
        Some(&snapshot)
    );
}

#[test]
fn passing_test_evidence_keeps_the_workspace_revision_it_proved() {
    let retry_test = test(1, "retry::retries_transient_failure");
    let test_run = TestRunResult {
        outcomes: vec![TestOutcome {
            test: retry_test.reference,
            status: TestStatus::Passed,
            detail: String::new(),
        }],
        workspace_revision: WorkspaceRevision::new("workspace_revision_1"),
    };
    let state = reduce_knowledge(
        KnowledgeState::default(),
        workspace_observed(
            "workspace_revision_1",
            Vec::new(),
            Vec::new(),
            vec![retry_test],
        ),
    );
    let state = reduce_knowledge(state, Observation::TestRunResult(test_run.clone()));

    let state = reduce_knowledge(
        state,
        workspace_observed("workspace_revision_2", Vec::new(), Vec::new(), Vec::new()),
    );

    assert!(test_run.passed());
    assert_eq!(state.test_runs, vec![test_run]);
    assert_eq!(
        state.workspace_revision,
        Some(WorkspaceRevision::new("workspace_revision_2"))
    );
    assert_eq!(
        state.test_runs[0].workspace_revision,
        WorkspaceRevision::new("workspace_revision_1")
    );
}

#[test]
fn changing_workspace_identity_clears_workspace_scoped_history() {
    let first_file = file(1, "src/first.rs");
    let first_ref = first_file.reference;
    let revision = Revision::new("same-revision-token");
    let state = reduce_knowledge(
        KnowledgeState::default(),
        workspace_observed(
            "same-workspace-revision-token",
            vec![ObservedFile::new(first_file, revision.clone())],
            vec![first_ref],
            Vec::new(),
        ),
    );
    let state = reduce_knowledge(
        state,
        ReadResult::new(FileSnapshot::new(first_ref, revision.clone(), "first")),
    );
    let second_file = file(1, "src/second.rs");
    let state = reduce_knowledge(
        state,
        WorkspaceObserved::new(
            WorkspaceId::new("workspace_2"),
            "/other-workspace",
            WorkspaceRevision::new("same-workspace-revision-token"),
            vec![ObservedFile::new(second_file.clone(), revision.clone())],
            vec![second_file.reference],
            Vec::new(),
        ),
    );

    assert!(state.file_snapshots.is_empty());
    assert!(state.test_runs.is_empty());
    assert!(state.search_results.is_empty());
    assert_eq!(
        state.file_catalog,
        BTreeMap::from([(FileId::new(1), second_file)])
    );
    assert_eq!(state.current_revisions.get(&first_ref), Some(&revision));
}

#[test]
fn knowledge_state_round_trips_through_json_with_snapshot_entries() {
    let source = file(1, "src/retry.rs");
    let tests_file = file(2, "tests/retry.rs");
    let source_ref = source.reference;
    let tests_file_ref = tests_file.reference;
    let retry_test = test(1, "retry::retries_transient_failure");
    let source_revision = Revision::new("source_revision_1");
    let tests_revision = Revision::new("tests_revision_1");
    let state = reduce_knowledge(
        KnowledgeState::default(),
        workspace_observed(
            "workspace_revision_1",
            vec![
                ObservedFile::new(source, source_revision.clone()),
                ObservedFile::new(tests_file, tests_revision.clone()),
            ],
            vec![source_ref],
            vec![retry_test.clone()],
        ),
    );
    let state = reduce_knowledge(
        state,
        ReadResult::new(FileSnapshot::new(
            tests_file_ref,
            tests_revision,
            "#[test]\nfn retry_succeeds() {}\n",
        )),
    );
    let state = reduce_knowledge(
        state,
        ReadResult::new(FileSnapshot::new(
            source_ref,
            source_revision,
            "const RETRIES: usize = 1;\n",
        )),
    );
    let state = reduce_knowledge(
        state,
        TestRunResult {
            outcomes: vec![TestOutcome {
                test: retry_test.reference,
                status: TestStatus::Passed,
                detail: String::new(),
            }],
            workspace_revision: WorkspaceRevision::new("workspace_revision_1"),
        },
    );

    let value = serde_json::to_value(&state).expect("knowledge should serialize");
    let snapshots = value
        .get("file_snapshots")
        .expect("serialized knowledge should contain snapshots");
    assert!(snapshots.is_array());
    let restored: KnowledgeState =
        serde_json::from_value(value).expect("serialized knowledge should deserialize");

    assert_eq!(restored, state);
}

#[test]
fn knowledge_state_serialization_is_stable_across_snapshot_insertion_order() {
    let source_ref = FileRef::new(FileId::new(1));
    let tests_ref = FileRef::new(FileId::new(2));
    let source_revision = Revision::new("source_revision_1");
    let tests_revision = Revision::new("tests_revision_1");
    let source_snapshot = FileSnapshot::new(
        source_ref,
        source_revision.clone(),
        "const RETRIES: usize = 1;\n",
    );
    let tests_snapshot = FileSnapshot::new(
        tests_ref,
        tests_revision.clone(),
        "#[test]\nfn retry_succeeds() {}\n",
    );
    let mut source_first = KnowledgeState::default();
    source_first.file_snapshots.insert(
        (source_ref, source_revision.clone()),
        source_snapshot.clone(),
    );
    source_first
        .file_snapshots
        .insert((tests_ref, tests_revision.clone()), tests_snapshot.clone());
    let mut tests_first = KnowledgeState::default();
    tests_first
        .file_snapshots
        .insert((tests_ref, tests_revision), tests_snapshot);
    tests_first
        .file_snapshots
        .insert((source_ref, source_revision), source_snapshot);

    let source_first = serde_json::to_value(source_first).expect("knowledge should serialize");
    let tests_first = serde_json::to_value(tests_first).expect("knowledge should serialize");

    assert_eq!(source_first, tests_first);
}
