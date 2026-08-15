use std::collections::BTreeMap;

use harness::actions::{Action, Edit, Finish, FinishStatus, Read, RunTests};
use harness::contract::build_action_contract;
use harness::knowledge::{KnowledgeState, reduce_knowledge};
use harness::observations::{
    Observation, ObservedFile, ReadResult, TestOutcome, TestRunResult, TestStatus,
    WorkspaceObserved,
};
use harness::types::{
    FileId, FileRef, FileSnapshot, KnownFile, KnownTest, RelativePath, Revision, TestId, TestRef,
    WorkspaceId, WorkspaceRevision,
};

fn source_file() -> KnownFile {
    KnownFile::new(
        FileRef::new(FileId::new(1)),
        RelativePath::new("src/retry.rs"),
    )
}

fn retry_test() -> KnownTest {
    KnownTest::new(
        TestRef::new(TestId::new(1)),
        "tests/retry.rs::retry_succeeds",
    )
}

fn observe_workspace(
    file: &KnownFile,
    file_revision: &Revision,
    workspace_revision: &WorkspaceRevision,
    editable_files: Vec<FileRef>,
    tests: Vec<KnownTest>,
) -> Observation {
    Observation::WorkspaceObserved(WorkspaceObserved {
        workspace_id: WorkspaceId::new("workspace-1"),
        root: String::from("/workspace"),
        workspace_revision: workspace_revision.clone(),
        files: vec![ObservedFile {
            file: file.clone(),
            revision: file_revision.clone(),
        }],
        editable_files,
        tests,
    })
}

#[test]
fn observed_files_define_the_readable_runtime_domain() {
    let source = source_file();
    let source_ref = source.reference();
    let unknown_ref = FileRef::new(FileId::new(2));
    let state = reduce_knowledge(
        KnowledgeState::default(),
        observe_workspace(
            &source,
            &Revision::new("1"),
            &WorkspaceRevision::new("workspace-revision-1"),
            Vec::new(),
            Vec::new(),
        ),
    );

    let contract = build_action_contract(&state);

    assert_eq!(contract.readable_files, vec![source_ref]);
    assert_eq!(
        contract.readable_file_labels,
        BTreeMap::from([(source_ref, source.path.clone())])
    );
    assert!(contract.allows(&Action::Read(Read { file: source_ref })));
    assert!(!contract.allows(&Action::Read(Read { file: unknown_ref })));
}

#[test]
fn search_requires_an_observed_workspace_file_domain() {
    let empty_contract = build_action_contract(&KnowledgeState::default());

    assert!(!empty_contract.can_search);
    assert!(!empty_contract.allows(&Action::Search(harness::actions::Search::new("retry"))));
}

#[test]
fn edit_requires_an_editable_snapshot_at_the_current_revision() {
    let source = source_file();
    let source_ref = source.reference();
    let revision_1 = Revision::new("1");
    let workspace_revision_1 = WorkspaceRevision::new("workspace-revision-1");
    let mut state = reduce_knowledge(
        KnowledgeState::default(),
        observe_workspace(
            &source,
            &revision_1,
            &workspace_revision_1,
            vec![source_ref],
            Vec::new(),
        ),
    );
    let edit = Action::Edit(Edit {
        file: source_ref,
        base_revision: revision_1.clone(),
        search: String::from("RETRIES = 1"),
        replacement: String::from("RETRIES = 2"),
    });

    assert!(build_action_contract(&state).editable_files.is_empty());
    assert!(!build_action_contract(&state).allows(&edit));

    let snapshot = FileSnapshot::new(source_ref, revision_1.clone(), "RETRIES = 1\n");
    state = reduce_knowledge(
        state,
        Observation::ReadResult(ReadResult {
            snapshot: snapshot.clone(),
        }),
    );
    let contract = build_action_contract(&state);
    let edit_domain = contract.editable_files.get(&source_ref);
    let Some(edit_domain) = edit_domain else {
        panic!("the current editable snapshot should define an edit domain");
    };

    assert_eq!(edit_domain.revision, revision_1);
    assert_eq!(edit_domain.snapshot, snapshot);
    assert!(contract.allows(&edit));

    state = reduce_knowledge(
        state,
        observe_workspace(
            &source,
            &Revision::new("2"),
            &WorkspaceRevision::new("workspace-revision-2"),
            vec![source_ref],
            Vec::new(),
        ),
    );
    let contract = build_action_contract(&state);

    assert!(contract.editable_files.is_empty());
    assert!(!contract.allows(&edit));
}

#[test]
fn edit_search_must_be_a_unique_non_empty_exact_snapshot_substring() {
    let source = source_file();
    let source_ref = source.reference();
    let revision = Revision::new("1");
    let mut state = reduce_knowledge(
        KnowledgeState::default(),
        observe_workspace(
            &source,
            &revision,
            &WorkspaceRevision::new("workspace-revision-1"),
            vec![source_ref],
            Vec::new(),
        ),
    );
    state = reduce_knowledge(
        state,
        Observation::ReadResult(ReadResult {
            snapshot: FileSnapshot::new(
                source_ref,
                revision.clone(),
                "retry()\nretry()\nunique()\n",
            ),
        }),
    );
    let contract = build_action_contract(&state);

    let allowed = Action::Edit(Edit {
        file: source_ref,
        base_revision: revision.clone(),
        search: String::from("unique()"),
        replacement: String::from("fixed()"),
    });
    let repeated = Action::Edit(Edit {
        file: source_ref,
        base_revision: revision.clone(),
        search: String::from("retry()"),
        replacement: String::from("fixed()"),
    });
    let empty = Action::Edit(Edit {
        file: source_ref,
        base_revision: revision.clone(),
        search: String::new(),
        replacement: String::from("fixed()"),
    });
    let absent = Action::Edit(Edit {
        file: source_ref,
        base_revision: revision,
        search: String::from("missing()"),
        replacement: String::from("fixed()"),
    });

    assert!(contract.allows(&allowed));
    assert!(!contract.allows(&repeated));
    assert!(!contract.allows(&empty));
    assert!(!contract.allows(&absent));
}

#[test]
fn discovered_test_references_define_the_runnable_runtime_domain() {
    let source = source_file();
    let discovered = retry_test();
    let discovered_ref = discovered.reference();
    let unknown_ref = TestRef::new(TestId::new(2));
    let state = reduce_knowledge(
        KnowledgeState::default(),
        observe_workspace(
            &source,
            &Revision::new("1"),
            &WorkspaceRevision::new("workspace-revision-1"),
            Vec::new(),
            vec![discovered.clone()],
        ),
    );
    let contract = build_action_contract(&state);

    assert_eq!(contract.runnable_tests, vec![discovered_ref]);
    assert_eq!(
        contract.runnable_test_labels,
        BTreeMap::from([(discovered_ref, discovered.name.clone())])
    );
    assert!(contract.allows(&Action::RunTests(RunTests {
        tests: vec![discovered_ref],
    })));
    assert!(!contract.allows(&Action::RunTests(RunTests { tests: Vec::new() })));
    assert!(!contract.allows(&Action::RunTests(RunTests {
        tests: vec![discovered_ref, unknown_ref],
    })));
}

#[test]
fn finish_fixed_requires_passing_evidence_for_the_current_workspace_revision() {
    let source = source_file();
    let source_ref = source.reference();
    let test = retry_test();
    let test_ref = test.reference();
    let workspace_revision_1 = WorkspaceRevision::new("workspace-revision-1");
    let mut state = reduce_knowledge(
        KnowledgeState::default(),
        observe_workspace(
            &source,
            &Revision::new("1"),
            &workspace_revision_1,
            vec![source_ref],
            vec![test.clone()],
        ),
    );
    let fixed = Action::Finish(Finish {
        status: FinishStatus::Fixed,
        summary: String::from("Fixed retry behavior"),
    });
    let blocked = Action::Finish(Finish {
        status: FinishStatus::Blocked,
        summary: String::from("Need an unavailable dependency"),
    });
    let no_change = Action::Finish(Finish {
        status: FinishStatus::NoChangeRequired,
        summary: String::from("Already correct"),
    });

    let contract = build_action_contract(&state);
    assert!(!contract.finish_statuses.contains(&FinishStatus::Fixed));
    assert!(!contract.allows(&fixed));
    assert!(contract.allows(&blocked));
    assert!(contract.allows(&no_change));

    state = reduce_knowledge(
        state,
        Observation::TestRunResult(TestRunResult {
            outcomes: vec![TestOutcome {
                test: test_ref,
                status: TestStatus::Failed,
                detail: String::new(),
            }],
            workspace_revision: workspace_revision_1.clone(),
        }),
    );
    assert!(
        !build_action_contract(&state)
            .finish_statuses
            .contains(&FinishStatus::Fixed)
    );

    state = reduce_knowledge(
        state,
        Observation::TestRunResult(TestRunResult {
            outcomes: vec![TestOutcome {
                test: test_ref,
                status: TestStatus::Passed,
                detail: String::new(),
            }],
            workspace_revision: workspace_revision_1,
        }),
    );
    let contract = build_action_contract(&state);
    assert!(contract.finish_statuses.contains(&FinishStatus::Fixed));
    assert!(contract.allows(&fixed));

    state = reduce_knowledge(
        state,
        observe_workspace(
            &source,
            &Revision::new("2"),
            &WorkspaceRevision::new("workspace-revision-2"),
            vec![source_ref],
            vec![test],
        ),
    );
    let contract = build_action_contract(&state);
    assert!(!contract.finish_statuses.contains(&FinishStatus::Fixed));
    assert!(!contract.allows(&fixed));
}

#[test]
fn empty_passing_test_run_does_not_prove_fixed() {
    let source = source_file();
    let workspace_revision = WorkspaceRevision::new("workspace-revision-1");
    let mut state = reduce_knowledge(
        KnowledgeState::default(),
        observe_workspace(
            &source,
            &Revision::new("1"),
            &workspace_revision,
            Vec::new(),
            Vec::new(),
        ),
    );
    state = reduce_knowledge(
        state,
        Observation::TestRunResult(TestRunResult {
            outcomes: Vec::new(),
            workspace_revision,
        }),
    );

    assert!(
        !build_action_contract(&state)
            .finish_statuses
            .contains(&FinishStatus::Fixed)
    );
}
