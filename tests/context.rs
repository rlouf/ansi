use harness::actions::{Action, Read, RunTests};
use harness::context::{
    ContextBlock, ContextConfig, ContextObservation, ModelContext, ObservationFormat,
    WorkspaceView, project_context,
};
use harness::contract::build_action_contract;
use harness::knowledge::{KnowledgeState, reduce_knowledge};
use harness::observations::{
    EditRejected, EditRejectionReason, EditResult, Observation, ObservedFile, ReadResult,
    SearchMatch, SearchResult, StaleRevision, TestOutcome, TestRunResult, TestStatus,
    WorkspaceObserved,
};
use harness::types::{
    FileId, FileRef, FileSnapshot, KnownFile, KnownTest, RelativePath, Revision, TestId, TestRef,
    WorkspaceId, WorkspaceRevision,
};

fn known_file(id: u64, path: &str) -> KnownFile {
    KnownFile::new(FileRef::new(FileId::new(id)), RelativePath::new(path))
}

fn context_config(
    workspace: WorkspaceView,
    history_observations: usize,
    observation_format: ObservationFormat,
) -> ContextConfig {
    ContextConfig::new(workspace, history_observations, observation_format)
}

fn project(
    task: &str,
    state: &KnowledgeState,
    history: &[ContextObservation],
    config: &ContextConfig,
) -> ModelContext {
    project_context(task, state, history, config)
}

fn workspace_contract() -> (KnowledgeState, FileRef, TestRef) {
    let source = known_file(1, "src/retry.rs");
    let source_reference = source.reference();
    let test = KnownTest::new(TestRef::new(TestId::new(1)), "tests/retry.rs::retry_passes");
    let test_reference = test.reference();
    let revision = Revision::new("1");
    let state = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            vec![ObservedFile::new(source, revision.clone())],
            vec![source_reference],
            vec![test],
        ),
    );
    let state = reduce_knowledge(
        state,
        ReadResult::new(FileSnapshot::new(
            source_reference,
            revision,
            "pub fn retry() -> bool { false }\n",
        )),
    );
    (state, source_reference, test_reference)
}

fn history_block(context: &ModelContext) -> &harness::context::ObservationHistory {
    for block in context.blocks() {
        if let ContextBlock::History(history) = block {
            return history;
        }
    }
    panic!("the projected context should contain observation history")
}

#[test]
fn top_level_context_is_lossy_while_contract_retains_complete_domains() {
    let mut observed_files = Vec::new();
    let mut source_references = Vec::new();
    let mut tests = Vec::new();

    for index in 0..20 {
        let file = known_file(index, &format!("src/module_{index}.rs"));
        source_references.push(file.reference());
        observed_files.push(ObservedFile::new(file, Revision::new("1")));
    }

    let manifest = known_file(20, "Cargo.toml");
    observed_files.push(ObservedFile::new(manifest.clone(), Revision::new("1")));
    for index in 0..12 {
        tests.push(KnownTest::new(
            TestRef::new(TestId::new(index)),
            format!("tests/generated.rs::case_{index}"),
        ));
    }

    let state = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            observed_files,
            source_references.clone(),
            tests,
        ),
    );
    let config = context_config(WorkspaceView::TopLevel, 0, ObservationFormat::Structured);
    let context = project("Fix retry behavior", &state, &[], &config);
    let contract = build_action_contract(&state);
    let rendered = context.render();

    match &context.blocks()[0] {
        ContextBlock::Task(task) => assert_eq!(task, "Fix retry behavior"),
        ContextBlock::Workspace(_workspace) => panic!("the task block should be first"),
        ContextBlock::InspectedFiles(_files) => panic!("the task block should be first"),
        ContextBlock::History(_history) => panic!("the task block should be first"),
    }
    assert!(rendered.contains("src/"));
    assert!(rendered.contains("Cargo.toml"));

    for index in 0..20 {
        assert!(!rendered.contains(&format!("src/module_{index}.rs")));
    }

    assert_eq!(contract.readable_files().len(), 21);
    assert_eq!(contract.readable_file_labels.len(), 21);
    assert_eq!(contract.runnable_test_labels.len(), 12);
    assert!(contract.readable_files().contains(&manifest.reference()));
    assert_eq!(
        contract.readable_file_labels.get(&manifest.reference()),
        Some(&manifest.path)
    );

    for file in source_references {
        assert!(contract.readable_files().contains(&file));
    }
    for index in 0..12 {
        assert!(!rendered.contains(&format!("tests/generated.rs::case_{index}")));
    }
}

#[test]
fn bounded_context_keeps_omitted_counts_as_typed_data() {
    let mut observed_files = Vec::new();
    let mut references = Vec::new();
    for index in 0..20 {
        let file = known_file(index, &format!("file_{index:02}.rs"));
        references.push(file.reference());
        observed_files.push(ObservedFile::new(file, Revision::new("1")));
    }
    let mut state = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            observed_files,
            references.clone(),
            Vec::new(),
        ),
    );
    for file in references {
        state = reduce_knowledge(
            state,
            ReadResult::new(FileSnapshot::new(file, Revision::new("1"), "content")),
        );
    }

    let config = context_config(WorkspaceView::TopLevel, 0, ObservationFormat::Structured);
    let context = project("Inspect the flat repository", &state, &[], &config);
    let blocks = context.blocks();

    assert_eq!(blocks.len(), 3);
    let ContextBlock::Workspace(workspace) = &blocks[1] else {
        panic!("the second block should contain the workspace projection")
    };
    assert_eq!(workspace.entries().len(), 8);
    assert_eq!(workspace.entries()[0], "file_00.rs");
    assert_eq!(workspace.entries()[7], "file_07.rs");
    assert_eq!(workspace.omitted(), 12);

    let ContextBlock::InspectedFiles(inspected) = &blocks[2] else {
        panic!("the third block should contain inspected files")
    };
    assert_eq!(inspected.entries().len(), 10);
    assert_eq!(inspected.entries()[0], "file_00.rs");
    assert_eq!(inspected.entries()[9], "file_09.rs");
    assert_eq!(inspected.omitted(), 10);

    let rendered = context.render();
    assert!(rendered.contains("... 12 more workspace entries"));
    assert!(rendered.contains("... 10 more inspected files"));
    for entry in workspace.entries() {
        assert!(!entry.starts_with("..."));
    }
    for entry in inspected.entries() {
        assert!(!entry.starts_with("..."));
    }
}

#[test]
fn workspace_modes_change_only_the_projected_inventory() {
    let files = [
        known_file(1, "src/retry.rs"),
        known_file(2, "tests/retry.rs"),
        known_file(3, "Cargo.toml"),
    ];
    let mut observed_files = Vec::new();
    for file in files {
        observed_files.push(ObservedFile::new(file, Revision::new("1")));
    }
    let state = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            observed_files,
            Vec::new(),
            Vec::new(),
        ),
    );
    let none = project(
        "Inspect retry behavior",
        &state,
        &[],
        &context_config(WorkspaceView::None, 0, ObservationFormat::Structured),
    );
    let top_level = project(
        "Inspect retry behavior",
        &state,
        &[],
        &context_config(WorkspaceView::TopLevel, 0, ObservationFormat::Structured),
    );
    let full = project(
        "Inspect retry behavior",
        &state,
        &[],
        &context_config(WorkspaceView::Full, 0, ObservationFormat::Structured),
    );

    assert_eq!(none.blocks().len(), 1);
    assert!(!none.render().contains("Workspace:\n"));

    let ContextBlock::Workspace(top_level) = &top_level.blocks()[1] else {
        panic!("top-level mode should include a workspace block")
    };
    assert_eq!(
        top_level.entries(),
        &[
            String::from("Cargo.toml"),
            String::from("src/"),
            String::from("tests/")
        ]
    );
    assert_eq!(top_level.omitted(), 0);

    let ContextBlock::Workspace(full) = &full.blocks()[1] else {
        panic!("full mode should include a workspace block")
    };
    assert_eq!(
        full.entries(),
        &[
            String::from("Cargo.toml"),
            String::from("src/retry.rs"),
            String::from("tests/retry.rs"),
        ]
    );
    assert_eq!(full.omitted(), 0);
}

#[test]
fn context_configuration_cannot_narrow_or_expand_the_action_contract() {
    let (state, source, test) = workspace_contract();
    let expected = build_action_contract(&state);
    let configs = [
        context_config(WorkspaceView::None, 0, ObservationFormat::Structured),
        context_config(WorkspaceView::TopLevel, 3, ObservationFormat::NativeLike),
        context_config(WorkspaceView::Full, 10, ObservationFormat::Structured),
    ];

    for config in configs {
        let context = project("Fix retry behavior", &state, &[], &config);
        let contract = build_action_contract(&state);

        assert_eq!(contract, expected);
        assert!(contract.readable_files.contains(&source));
        assert!(contract.editable_files.contains_key(&source));
        assert!(contract.runnable_tests.contains(&test));

        if config.workspace_view() == WorkspaceView::None {
            for block in context.blocks() {
                match block {
                    ContextBlock::Task(_task) => {}
                    ContextBlock::Workspace(_workspace) => {
                        panic!("the none view must omit ambient inventory")
                    }
                    ContextBlock::InspectedFiles(_files) => {}
                    ContextBlock::History(_history) => {}
                }
            }
        }
    }
}

#[test]
fn model_visible_text_does_not_mint_authoritative_references() {
    let (state, source, test) = workspace_contract();
    let config = context_config(WorkspaceView::None, 0, ObservationFormat::Structured);
    let context = project(
        "Inspect src/unknown.rs, then read file_999 and run test_999",
        &state,
        &[],
        &config,
    );
    let contract = build_action_contract(&state);
    let unknown_file = FileRef::new(FileId::new(999));
    let unknown_test = TestRef::new(TestId::new(999));

    assert!(context.render().contains("src/unknown.rs"));
    assert!(context.render().contains("file_999"));
    assert!(context.render().contains("test_999"));
    assert_eq!(contract.readable_files, vec![source]);
    assert_eq!(contract.runnable_tests, vec![test]);
    assert!(!contract.allows(&Action::Read(Read::new(unknown_file))));
    assert!(!contract.allows(&Action::RunTests(RunTests::new(vec![unknown_test]))));
}

#[test]
fn structured_ambient_history_does_not_bypass_workspace_projection() {
    let (state, _source, _test) = workspace_contract();
    let workspace_id = WorkspaceId::new("workspace-1");
    let contract = build_action_contract(&state);
    let hidden_file = known_file(999, "secret/hidden.rs");
    let hidden_test = KnownTest::new(
        TestRef::new(TestId::new(999)),
        "secret/hidden.rs::hidden_test",
    );
    let observation = Observation::from(WorkspaceObserved::new(
        workspace_id.clone(),
        "/workspace",
        WorkspaceRevision::new("workspace-revision-1"),
        vec![ObservedFile::new(hidden_file.clone(), Revision::new("1"))],
        vec![hidden_file.reference()],
        vec![hidden_test],
    ));
    let history = vec![ContextObservation::new(
        1,
        &workspace_id,
        &observation,
        &contract,
    )];
    let context = project(
        "Inspect retry behavior",
        &state,
        &history,
        &context_config(WorkspaceView::None, 1, ObservationFormat::Structured),
    );
    let rendered = context.render();

    assert!(rendered.contains(r#""observation":"workspace_observed""#));
    assert!(rendered.contains(r#""file_count":1"#));
    assert!(rendered.contains(r#""test_count":1"#));
    assert!(!rendered.contains("secret/hidden.rs"));
    assert!(!rendered.contains("hidden_test"));
    assert!(!rendered.contains("file_999"));
    assert!(!rendered.contains("test_999"));
}

#[test]
fn history_text_does_not_mint_authoritative_references() {
    let (state, source, test) = workspace_contract();
    let workspace_id = WorkspaceId::new("workspace-1");
    let contract = build_action_contract(&state);
    let observation = Observation::from(ReadResult::new(FileSnapshot::new(
        source,
        Revision::new("1"),
        "src/unknown.rs file_999 test_999\n",
    )));
    let history = vec![ContextObservation::new(
        1,
        &workspace_id,
        &observation,
        &contract,
    )];

    for format in [ObservationFormat::Structured, ObservationFormat::NativeLike] {
        let context = project(
            "Inspect retry behavior",
            &state,
            &history,
            &context_config(WorkspaceView::None, 1, format),
        );
        let projected_contract = build_action_contract(&state);

        assert!(context.render().contains("src/unknown.rs"));
        assert_eq!(projected_contract.readable_files, vec![source]);
        assert_eq!(projected_contract.runnable_tests, vec![test]);
        assert!(
            !projected_contract.allows(&Action::Read(Read::new(FileRef::new(FileId::new(999)))))
        );
        assert!(
            !projected_contract.allows(&Action::RunTests(RunTests::new(vec![TestRef::new(
                TestId::new(999)
            ),])))
        );
    }
}

#[test]
fn full_workspace_view_is_not_limited_to_the_top_level_summary_size() {
    let mut files = Vec::new();
    for index in 0..12 {
        files.push(ObservedFile::new(
            known_file(index, &format!("src/module_{index:02}.rs")),
            Revision::new("1"),
        ));
    }
    let state = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            files,
            Vec::new(),
            Vec::new(),
        ),
    );
    let context = project(
        "Inspect every module",
        &state,
        &[],
        &context_config(WorkspaceView::Full, 0, ObservationFormat::Structured),
    );
    let ContextBlock::Workspace(workspace) = &context.blocks()[1] else {
        panic!("full mode should include a workspace block")
    };

    assert_eq!(workspace.entries().len(), 12);
    assert_eq!(workspace.omitted(), 0);
    assert_eq!(workspace.entries()[0], "src/module_00.rs");
    assert_eq!(workspace.entries()[11], "src/module_11.rs");
}

#[test]
fn context_projection_is_deterministic_across_observation_insertion_order() {
    let first = known_file(1, "src/retry.rs");
    let second = known_file(2, "tests/retry.rs");
    let observed = [
        ObservedFile::new(first, Revision::new("1")),
        ObservedFile::new(second, Revision::new("1")),
    ];
    let forward = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            observed.to_vec(),
            Vec::new(),
            Vec::new(),
        ),
    );
    let reverse = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            observed.into_iter().rev().collect(),
            Vec::new(),
            Vec::new(),
        ),
    );
    let config = context_config(WorkspaceView::Full, 0, ObservationFormat::Structured);
    let forward = project("Inspect retry behavior", &forward, &[], &config);
    let reverse = project("Inspect retry behavior", &reverse, &[], &config);
    let forward_rendered = forward.render();
    let reverse_rendered = reverse.render();

    assert_eq!(forward, reverse);
    assert_eq!(forward_rendered, reverse_rendered);
    assert_eq!(
        blake3::hash(forward_rendered.as_bytes()),
        blake3::hash(reverse_rendered.as_bytes())
    );
}

#[test]
fn full_workspace_view_excludes_files_missing_from_the_current_observation() {
    let retained = known_file(1, "src/retry.rs");
    let removed = known_file(2, "src/removed.rs");
    let state = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            vec![
                ObservedFile::new(retained.clone(), Revision::new("1")),
                ObservedFile::new(removed.clone(), Revision::new("1")),
            ],
            Vec::new(),
            Vec::new(),
        ),
    );
    let state = reduce_knowledge(
        state,
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-2"),
            vec![ObservedFile::new(retained, Revision::new("1"))],
            Vec::new(),
            Vec::new(),
        ),
    );
    let context = project(
        "Inspect current files",
        &state,
        &[],
        &context_config(WorkspaceView::Full, 0, ObservationFormat::Structured),
    );
    let ContextBlock::Workspace(workspace) = &context.blocks()[1] else {
        panic!("full mode should include a workspace block")
    };

    assert_eq!(workspace.entries(), &[String::from("src/retry.rs")]);
    assert!(state.file_catalog.contains_key(&removed.reference().id));
}

#[test]
fn history_keeps_only_the_last_n_observations_in_chronological_order() {
    let (state, source, _test) = workspace_contract();
    let workspace_id = WorkspaceId::new("workspace-1");
    let contract = build_action_contract(&state);
    let first = Observation::from(ReadResult::new(FileSnapshot::new(
        source,
        Revision::new("1"),
        "first observation\n",
    )));
    let second = Observation::from(ReadResult::new(FileSnapshot::new(
        source,
        Revision::new("1"),
        "second observation\n",
    )));
    let third = Observation::from(ReadResult::new(FileSnapshot::new(
        source,
        Revision::new("1"),
        "third observation\n",
    )));
    let history = vec![
        ContextObservation::new(1, &workspace_id, &first, &contract),
        ContextObservation::new(2, &workspace_id, &second, &contract),
        ContextObservation::new(3, &workspace_id, &third, &contract),
    ];
    let config = context_config(WorkspaceView::None, 2, ObservationFormat::Structured);
    let context = project("Inspect retry behavior", &state, &history, &config);
    let history = history_block(&context);

    assert_eq!(history.observations().len(), 2);
    assert_eq!(history.omitted(), 1);
    assert_eq!(history.observations()[0].iteration(), 2);
    assert_eq!(history.observations()[1].iteration(), 3);
    assert!(
        history.observations()[0]
            .content()
            .contains("second observation")
    );

    let rendered = context.render();
    let second_position = rendered
        .find("second observation")
        .expect("the second observation should be retained");
    let third_position = rendered
        .find("third observation")
        .expect("the third observation should be retained");
    assert!(second_position < third_position);
    assert!(!rendered.contains("first observation"));
}

#[test]
fn observation_format_selects_structured_or_native_like_history_rendering() {
    let (state, source, _test) = workspace_contract();
    let workspace_id = WorkspaceId::new("workspace-1");
    let contract = build_action_contract(&state);
    let observation = Observation::from(ReadResult::new(FileSnapshot::new(
        source,
        Revision::new("1"),
        "pub fn retry() -> bool { false }\n",
    )));
    let history = vec![ContextObservation::new(
        1,
        &workspace_id,
        &observation,
        &contract,
    )];
    let structured = project(
        "Inspect retry behavior",
        &state,
        &history,
        &context_config(WorkspaceView::None, 1, ObservationFormat::Structured),
    );
    let native = project(
        "Inspect retry behavior",
        &state,
        &history,
        &context_config(WorkspaceView::None, 1, ObservationFormat::NativeLike),
    );
    let structured_observation = history_block(&structured).observations()[0].content();
    let native_observation = history_block(&native).observations()[0].content();

    assert!(structured_observation.contains(r#""observation":"read_result""#));
    assert!(structured_observation.contains(r#""file":"file_1""#));
    assert!(!structured_observation.contains("src/retry.rs"));

    assert!(native_observation.contains("src/retry.rs"));
    assert!(native_observation.contains("pub fn retry() -> bool { false }"));
    assert!(!native_observation.contains(r#""observation":"read_result""#));

    let structured = structured.render();
    let native = native.render();

    assert_ne!(structured, native);
}

#[test]
fn native_like_history_renders_every_executor_observation_variant() {
    let (state, source, test) = workspace_contract();
    let workspace_id = WorkspaceId::new("workspace-1");
    let workspace_revision = WorkspaceRevision::new("workspace-revision-2");
    let contract = build_action_contract(&state);
    let observations = [
        Observation::SearchResult(SearchResult {
            query: String::from("retry"),
            matches: vec![SearchMatch {
                file: source,
                revision: Revision::new("1"),
                line_number: 1,
                line: String::from("pub fn retry() -> bool { false }"),
            }],
        }),
        Observation::EditResult(EditResult {
            file: source,
            previous_revision: Revision::new("1"),
            new_revision: Revision::new("2"),
            workspace_revision: workspace_revision.clone(),
        }),
        Observation::TestRunResult(TestRunResult {
            outcomes: vec![TestOutcome {
                test,
                status: TestStatus::Passed,
                detail: String::from("1 passed"),
            }],
            workspace_revision: workspace_revision.clone(),
        }),
        Observation::StaleRevision(StaleRevision {
            file: source,
            expected_revision: Revision::new("1"),
            actual_revision: Some(Revision::new("2")),
            workspace_revision,
        }),
        Observation::EditRejected(EditRejected {
            file: source,
            revision: Revision::new("2"),
            reason: EditRejectionReason::AmbiguousSearch,
        }),
    ];
    let mut history = Vec::new();
    for (index, observation) in observations.iter().enumerate() {
        history.push(ContextObservation::new(
            index + 1,
            &workspace_id,
            observation,
            &contract,
        ));
    }
    let config = context_config(WorkspaceView::None, 5, ObservationFormat::NativeLike);
    let context = project("Inspect retry behavior", &state, &history, &config);
    let history = history_block(&context);

    assert_eq!(history.observations().len(), 5);
    assert!(history.observations()[0].content().contains("$ rg retry"));
    assert!(
        history.observations()[0]
            .content()
            .contains("src/retry.rs:1")
    );
    assert!(
        history.observations()[1]
            .content()
            .contains("Edited src/retry.rs")
    );
    assert!(
        history.observations()[2]
            .content()
            .contains("tests/retry.rs::retry_passes: passed")
    );
    assert!(history.observations()[3].content().contains("Stale edit"));
    assert!(
        history.observations()[4]
            .content()
            .contains("Edit rejected")
    );
}

#[test]
fn history_does_not_resurrect_observations_from_an_earlier_workspace_segment() {
    let (state, source, _test) = workspace_contract();
    let workspace_a = WorkspaceId::new("workspace-1");
    let workspace_b = WorkspaceId::new("workspace-2");
    let contract = build_action_contract(&state);
    let first_a = Observation::from(ReadResult::new(FileSnapshot::new(
        source,
        Revision::new("1"),
        "first workspace-a observation\n",
    )));
    let workspace_b_observation = Observation::from(ReadResult::new(FileSnapshot::new(
        source,
        Revision::new("1"),
        "workspace-b observation\n",
    )));
    let second_a = Observation::from(ReadResult::new(FileSnapshot::new(
        source,
        Revision::new("1"),
        "second workspace-a observation\n",
    )));
    let history = vec![
        ContextObservation::new(1, &workspace_a, &first_a, &contract),
        ContextObservation::new(2, &workspace_b, &workspace_b_observation, &contract),
        ContextObservation::new(3, &workspace_a, &second_a, &contract),
    ];
    let config = context_config(WorkspaceView::None, 10, ObservationFormat::NativeLike);
    let context = project("Inspect retry behavior", &state, &history, &config);
    let history = history_block(&context);

    assert_eq!(history.observations().len(), 1);
    assert_eq!(history.observations()[0].iteration(), 3);
    assert!(
        history.observations()[0]
            .content()
            .contains("second workspace-a observation")
    );
    assert!(!context.render().contains("first workspace-a observation"));
    assert!(!context.render().contains("workspace-b observation"));
}
