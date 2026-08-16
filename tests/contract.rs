use std::collections::{BTreeMap, BTreeSet};

use harness::actions::{Action, Edit, Finish, FinishStatus, Read, RunTests, Search};
use harness::contract::{
    ActionContract, ActionSpaceRefinement, CollectionSelection, EditConstraints, FinishConstraints,
    ReadConstraints, RunTestsConstraints, SearchConstraints, Selection, StringConstraints,
    ToolRule, build_action_contract, resolve_refinement,
};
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

fn docs_file() -> KnownFile {
    KnownFile::new(
        FileRef::new(FileId::new(2)),
        RelativePath::new("docs/retry.md"),
    )
}

fn docs_test() -> KnownTest {
    KnownTest::new(
        TestRef::new(TestId::new(2)),
        "tests/docs.rs::retry_documented",
    )
}

struct PolicyFixture {
    contract: ActionContract,
    source: FileRef,
    docs: FileRef,
    retry_test: TestRef,
    docs_test: TestRef,
    revision: Revision,
}

fn policy_fixture() -> PolicyFixture {
    let source = source_file();
    let docs = docs_file();
    let source_ref = source.reference();
    let docs_ref = docs.reference();
    let retry_test = retry_test();
    let docs_test = docs_test();
    let revision = Revision::new("1");
    let mut state = reduce_knowledge(
        KnowledgeState::default(),
        Observation::WorkspaceObserved(WorkspaceObserved {
            workspace_id: WorkspaceId::new("workspace-1"),
            root: String::from("/workspace"),
            workspace_revision: WorkspaceRevision::new("workspace-revision-1"),
            files: vec![
                ObservedFile {
                    file: source,
                    revision: revision.clone(),
                },
                ObservedFile {
                    file: docs,
                    revision: Revision::new("2"),
                },
            ],
            editable_files: vec![source_ref, docs_ref],
            tests: vec![retry_test.clone(), docs_test.clone()],
        }),
    );
    state = reduce_knowledge(
        state,
        Observation::ReadResult(ReadResult {
            snapshot: FileSnapshot::new(source_ref, revision.clone(), "RETRIES = 1\nretry()\n"),
        }),
    );
    state = reduce_knowledge(
        state,
        Observation::ReadResult(ReadResult {
            snapshot: FileSnapshot::new(docs_ref, Revision::new("2"), "Document retry behavior\n"),
        }),
    );

    PolicyFixture {
        contract: build_action_contract(&state),
        source: source_ref,
        docs: docs_ref,
        retry_test: retry_test.reference(),
        docs_test: docs_test.reference(),
        revision,
    }
}

fn any_string_constraints() -> StringConstraints {
    StringConstraints {
        values: Selection::AnyValid,
        min_chars: None,
        max_chars: None,
    }
}

fn exact_string_constraints(value: &str) -> StringConstraints {
    StringConstraints {
        values: Selection::Only(BTreeSet::from([String::from(value)])),
        min_chars: None,
        max_chars: None,
    }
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

#[test]
fn inherit_refinement_preserves_semantic_action_validity() {
    let fixture = policy_fixture();
    let resolution = resolve_refinement(&fixture.contract, &ActionSpaceRefinement::default())
        .expect("an inherit-all refinement should resolve");
    let actions = [
        Action::Read(Read::new(fixture.source)),
        Action::Read(Read::new(FileRef::new(FileId::new(99)))),
        Action::Search(Search::new("retry")),
        Action::Search(Search::new("")),
        Action::Edit(Edit::new(
            fixture.source,
            fixture.revision.clone(),
            "RETRIES = 1",
            "RETRIES = 2",
        )),
        Action::RunTests(RunTests::new(vec![fixture.retry_test])),
        Action::Finish(Finish::new(FinishStatus::Blocked, "Cannot continue")),
    ];

    for action in actions {
        assert_eq!(
            resolution.effective.allows(&action),
            fixture.contract.allows(&action)
        );
    }
}

#[test]
fn disabled_tool_is_hidden_from_the_effective_action_contract() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        read: ToolRule::Disabled,
        ..ActionSpaceRefinement::default()
    };
    let resolution = resolve_refinement(&fixture.contract, &refinement)
        .expect("other inherited actions should keep the action space non-empty");
    let read = Action::Read(Read::new(fixture.source));
    let search = Action::Search(Search::new("retry"));

    assert!(fixture.contract.allows(&read));
    assert!(!resolution.effective.allows(&read));
    assert!(resolution.effective.allows(&search));
}

#[test]
fn known_file_and_test_constraints_narrow_effective_domains() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        read: ToolRule::Refine(ReadConstraints {
            files: Selection::Only(BTreeSet::from([fixture.source])),
        }),
        run_tests: ToolRule::Refine(RunTestsConstraints {
            tests: CollectionSelection::SubsetOf(BTreeSet::from([fixture.retry_test])),
            min_tests: 1,
            max_tests: Some(1),
        }),
        ..ActionSpaceRefinement::default()
    };
    let resolution = resolve_refinement(&fixture.contract, &refinement)
        .expect("known semantic references should resolve");

    assert!(
        resolution
            .effective
            .allows(&Action::Read(Read::new(fixture.source)))
    );
    assert!(
        !resolution
            .effective
            .allows(&Action::Read(Read::new(fixture.docs)))
    );
    assert!(
        resolution
            .effective
            .allows(&Action::RunTests(RunTests::new(vec![fixture.retry_test])))
    );
    assert!(
        !resolution
            .effective
            .allows(&Action::RunTests(RunTests::new(vec![fixture.docs_test])))
    );
}

#[test]
fn unknown_file_and_test_constraints_fail_closed() {
    let fixture = policy_fixture();
    let file_refinement = ActionSpaceRefinement {
        read: ToolRule::Refine(ReadConstraints {
            files: Selection::Only(BTreeSet::from([FileRef::new(FileId::new(99))])),
        }),
        ..ActionSpaceRefinement::default()
    };
    let test_refinement = ActionSpaceRefinement {
        run_tests: ToolRule::Refine(RunTestsConstraints {
            tests: CollectionSelection::SubsetOf(BTreeSet::from([TestRef::new(TestId::new(99))])),
            min_tests: 1,
            max_tests: None,
        }),
        ..ActionSpaceRefinement::default()
    };

    assert!(resolve_refinement(&fixture.contract, &file_refinement).is_err());
    assert!(resolve_refinement(&fixture.contract, &test_refinement).is_err());
}

#[test]
fn empty_only_selection_is_rejected() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        read: ToolRule::Refine(ReadConstraints {
            files: Selection::Only(BTreeSet::new()),
        }),
        ..ActionSpaceRefinement::default()
    };

    assert!(resolve_refinement(&fixture.contract, &refinement).is_err());
}

#[test]
fn invalid_string_bounds_are_rejected() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        search: ToolRule::Refine(SearchConstraints {
            query: StringConstraints {
                values: Selection::AnyValid,
                min_chars: Some(5),
                max_chars: Some(4),
            },
        }),
        ..ActionSpaceRefinement::default()
    };

    assert!(resolve_refinement(&fixture.contract, &refinement).is_err());
}

#[test]
fn string_constraints_reject_values_outside_the_selected_domain_and_bounds() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        search: ToolRule::Refine(SearchConstraints {
            query: StringConstraints {
                values: Selection::Only(BTreeSet::from([
                    String::from("retry"),
                    String::from("workspace"),
                ])),
                min_chars: Some(5),
                max_chars: Some(5),
            },
        }),
        ..ActionSpaceRefinement::default()
    };
    let resolution = resolve_refinement(&fixture.contract, &refinement)
        .expect("at least one selected query satisfies the length bounds");

    assert!(
        resolution
            .effective
            .allows(&Action::Search(Search::new("retry")))
    );
    assert!(
        !resolution
            .effective
            .allows(&Action::Search(Search::new("workspace")))
    );
    assert!(
        !resolution
            .effective
            .allows(&Action::Search(Search::new("other")))
    );
}

#[test]
fn invalid_test_cardinality_is_rejected() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        run_tests: ToolRule::Refine(RunTestsConstraints {
            tests: CollectionSelection::AnySubset,
            min_tests: 2,
            max_tests: Some(1),
        }),
        ..ActionSpaceRefinement::default()
    };

    assert!(resolve_refinement(&fixture.contract, &refinement).is_err());
}

#[test]
fn subset_test_selection_allows_unique_subsets_within_cardinality() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        run_tests: ToolRule::Refine(RunTestsConstraints {
            tests: CollectionSelection::SubsetOf(BTreeSet::from([
                fixture.retry_test,
                fixture.docs_test,
            ])),
            min_tests: 1,
            max_tests: Some(2),
        }),
        ..ActionSpaceRefinement::default()
    };
    let resolution = resolve_refinement(&fixture.contract, &refinement)
        .expect("the selected tests are runnable");

    assert!(
        resolution
            .effective
            .allows(&Action::RunTests(RunTests::new(vec![fixture.retry_test])))
    );
    assert!(
        resolution
            .effective
            .allows(&Action::RunTests(RunTests::new(vec![
                fixture.retry_test,
                fixture.docs_test
            ],)))
    );
}

#[test]
fn exact_test_selection_requires_the_complete_selected_set() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        run_tests: ToolRule::Refine(RunTestsConstraints {
            tests: CollectionSelection::Exactly(BTreeSet::from([
                fixture.retry_test,
                fixture.docs_test,
            ])),
            min_tests: 1,
            max_tests: Some(2),
        }),
        ..ActionSpaceRefinement::default()
    };
    let resolution = resolve_refinement(&fixture.contract, &refinement)
        .expect("the exact selected test set is runnable");

    assert!(
        !resolution
            .effective
            .allows(&Action::RunTests(RunTests::new(vec![fixture.retry_test])))
    );
    assert!(
        resolution
            .effective
            .allows(&Action::RunTests(RunTests::new(vec![
                fixture.retry_test,
                fixture.docs_test
            ],)))
    );
}

#[test]
fn duplicate_run_test_references_are_rejected_by_both_contract_layers() {
    let fixture = policy_fixture();
    let duplicate = Action::RunTests(RunTests::new(vec![fixture.retry_test, fixture.retry_test]));
    let resolution = resolve_refinement(&fixture.contract, &ActionSpaceRefinement::default())
        .expect("an inherit-all refinement should resolve");

    assert!(!fixture.contract.allows(&duplicate));
    assert!(!resolution.effective.allows(&duplicate));
}

#[test]
fn policy_constraints_reject_otherwise_semantically_valid_actions() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        finish: ToolRule::Refine(FinishConstraints {
            statuses: Selection::Only(BTreeSet::from([FinishStatus::Blocked])),
            summary: StringConstraints {
                values: Selection::AnyValid,
                min_chars: Some(5),
                max_chars: Some(20),
            },
        }),
        ..ActionSpaceRefinement::default()
    };
    let resolution = resolve_refinement(&fixture.contract, &refinement)
        .expect("the blocked finish domain should remain inhabited");
    let short = Action::Finish(Finish::new(FinishStatus::Blocked, "stop"));
    let valid = Action::Finish(Finish::new(FinishStatus::Blocked, "Cannot proceed"));
    let no_change = Action::Finish(Finish::new(
        FinishStatus::NoChangeRequired,
        "Already correct",
    ));

    assert!(fixture.contract.allows(&short));
    assert!(fixture.contract.allows(&no_change));
    assert!(!resolution.effective.allows(&short));
    assert!(resolution.effective.allows(&valid));
    assert!(!resolution.effective.allows(&no_change));
}

#[test]
fn edit_constraints_preserve_the_semantic_base_revision() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        edit: ToolRule::Refine(EditConstraints {
            files: Selection::Only(BTreeSet::from([fixture.source])),
            search: exact_string_constraints("RETRIES = 1"),
            replacement: any_string_constraints(),
        }),
        ..ActionSpaceRefinement::default()
    };
    let resolution = resolve_refinement(&fixture.contract, &refinement)
        .expect("the constrained edit exists in the semantic domain");
    let valid = Action::Edit(Edit::new(
        fixture.source,
        fixture.revision,
        "RETRIES = 1",
        "RETRIES = 2",
    ));
    let wrong_revision = Action::Edit(Edit::new(
        fixture.source,
        Revision::new("policy-selected"),
        "RETRIES = 1",
        "RETRIES = 2",
    ));

    assert!(resolution.effective.allows(&valid));
    assert!(!resolution.effective.allows(&wrong_revision));
}

#[test]
fn edit_constraints_with_no_semantically_valid_search_are_rejected() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        edit: ToolRule::Refine(EditConstraints {
            files: Selection::Only(BTreeSet::from([fixture.source])),
            search: exact_string_constraints("missing()"),
            replacement: any_string_constraints(),
        }),
        ..ActionSpaceRefinement::default()
    };

    assert!(resolve_refinement(&fixture.contract, &refinement).is_err());
}

#[test]
fn disabling_every_tool_rejects_an_empty_total_action_space() {
    let fixture = policy_fixture();
    let refinement = ActionSpaceRefinement {
        read: ToolRule::Disabled,
        search: ToolRule::Disabled,
        edit: ToolRule::Disabled,
        run_tests: ToolRule::Disabled,
        finish: ToolRule::Disabled,
    };

    assert!(resolve_refinement(&fixture.contract, &refinement).is_err());
}
