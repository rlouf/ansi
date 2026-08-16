use std::collections::{BTreeMap, VecDeque};

use harness::actions::{Action, Edit, Finish, FinishStatus, Read, RunTests};
use harness::compiler::{
    ConstraintMode, TestingConstraint, TestingConstraintCompiler, UnconstrainedCompiler,
};
use harness::context::{ContextConfig, ModelContext, ObservationFormat, WorkspaceView};
use harness::harness::{
    ActionOutcome, ActionSelection, AgentHarness, StepOutcome, TraceEntry, TraceOutcome,
};
use harness::model::{
    ActionPresentation, ActionSurfaceProfile, Model, ModelError, ModelGeneration, ModelOutput,
    ModelProfile, ModelUsage, ProfileIdentity, ScriptedModel,
};
use harness::observations::Observation;
use harness::types::Revision;
use harness::workspace::{InMemoryWorkspace, Workspace};

fn profile(name: &str, action_surface: ActionSurfaceProfile) -> ModelProfile {
    ModelProfile::new(ProfileIdentity::new(name), action_surface)
}

fn contextual_profile(context: ContextConfig) -> ModelProfile {
    profile("context-ablation", ActionSurfaceProfile::StructuredJson).with_context(context)
}

fn context_digest(context: &ModelContext) -> String {
    format!(
        "blake3:{}",
        blake3::hash(context.render().as_bytes()).to_hex()
    )
}

fn output(
    presentation: ActionPresentation,
    text: impl Into<String>,
    usage: Option<ModelUsage>,
) -> ModelOutput {
    ModelOutput {
        presentation,
        text: text.into(),
        usage,
    }
}

struct HybridScriptedModel {
    outputs: VecDeque<ModelOutput>,
}

impl HybridScriptedModel {
    fn new(outputs: Vec<ModelOutput>) -> Self {
        Self {
            outputs: outputs.into(),
        }
    }
}

impl Model<TestingConstraint> for HybridScriptedModel {
    fn generate(
        &mut self,
        _context: &ModelContext,
        _constraint: &TestingConstraint,
    ) -> Result<ModelGeneration, ModelError> {
        let Some(output) = self.outputs.pop_front() else {
            return Err(ModelError::ScriptExhausted);
        };
        Ok(ModelGeneration::Output(output))
    }
}

fn lowered_observation(entry: &TraceEntry) -> (&ModelOutput, &Action, &Observation) {
    let TraceOutcome::Action { selection, outcome } = &entry.outcome else {
        panic!("the successful step should record a selected action")
    };
    let ActionSelection::Lowered { output, action } = selection else {
        panic!("the raw model output should be recorded with its lowered action")
    };
    let ActionOutcome::Observation(observation) = outcome else {
        panic!("the selected action should produce a typed observation")
    };
    (output, action, observation)
}

#[test]
fn scripted_harness_rebuilds_runtime_domains_until_fixed_finish_is_evidenced() {
    let original_source = "pub fn retry() -> bool {\n    false\n}\n";
    let edited_source = "pub fn retry() -> bool {\n    true\n}\n";
    let test_name = "tests/retry.rs::retry_passes";
    let mut files = BTreeMap::from([
        (String::from("Cargo.toml"), String::from("[package]\n")),
        (String::from("src/retry.rs"), String::from(original_source)),
        (
            String::from("tests/retry.rs"),
            String::from("fn retry_passes() {}\n"),
        ),
    ]);
    for index in 0..12 {
        files.insert(
            format!("src/generated/module_{index}.rs"),
            format!("pub const VALUE_{index}: usize = {index};\n"),
        );
    }
    let workspace =
        InMemoryWorkspace::new(files, BTreeMap::from([(String::from(test_name), true)]));
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source should have an opaque reference");
    let retry_test = workspace
        .test_ref(test_name)
        .expect("the seeded test should have an opaque reference");
    let base_revision = workspace
        .current_revision(source)
        .expect("the seeded source revision should be readable")
        .expect("the seeded source should exist");
    let edited_revision = Revision::new(format!(
        "blake3:{}",
        blake3::hash(edited_source.as_bytes()).to_hex()
    ));
    let expected_finish = Finish::new(
        FinishStatus::Fixed,
        "The retry behavior is fixed and tested.",
    );
    let actions = vec![
        Action::Read(Read::new(source)),
        Action::Edit(Edit::new(source, base_revision.clone(), "false", "true")),
        Action::RunTests(RunTests::new(vec![retry_test])),
        Action::Finish(expected_finish.clone()),
    ];
    let expected_actions = actions.clone();
    let mut harness = AgentHarness::new(
        workspace,
        ScriptedModel::new(actions),
        TestingConstraintCompiler::new(),
        profile("generic-tools", ActionSurfaceProfile::StructuredJson),
    );

    let finish = harness
        .run("Fix the flaky retry test.")
        .expect("the valid scripted trajectory should finish");

    assert_eq!(finish, expected_finish);
    assert_eq!(
        harness.knowledge().current_revisions.get(&source),
        Some(&edited_revision)
    );
    assert_eq!(
        harness
            .knowledge()
            .file_snapshots
            .get(&(source, base_revision.clone()))
            .expect("the original read snapshot should remain historical")
            .content,
        original_source
    );
    let evidence = harness
        .knowledge()
        .test_runs
        .last()
        .expect("the test action should record typed evidence");
    assert!(evidence.passed());
    assert_eq!(
        Some(&evidence.workspace_revision),
        harness.knowledge().workspace_revision.as_ref()
    );

    let compilations = harness.compiler().history();
    assert_eq!(compilations.len(), 4);
    assert_eq!(compilations[0].contract().readable_files.len(), 15);
    assert!(compilations[0].contract().readable_files.contains(&source));
    assert!(compilations[0].contract().editable_files.is_empty());
    assert!(
        !compilations[0]
            .contract()
            .finish_statuses
            .contains(&FinishStatus::Fixed)
    );

    let edit_domain = compilations[1]
        .contract()
        .editable_files
        .get(&source)
        .expect("reading the current editable snapshot should enable edit");
    assert_eq!(edit_domain.revision, base_revision);
    assert_eq!(edit_domain.snapshot.content, original_source);

    assert!(compilations[2].contract().editable_files.is_empty());
    assert_eq!(compilations[2].contract().runnable_tests, vec![retry_test]);
    assert!(
        !compilations[2]
            .contract()
            .finish_statuses
            .contains(&FinishStatus::Fixed)
    );
    assert!(
        compilations[3]
            .contract()
            .finish_statuses
            .contains(&FinishStatus::Fixed)
    );
    for compilation in compilations {
        assert_eq!(
            compilation.profile(),
            &profile("generic-tools", ActionSurfaceProfile::StructuredJson)
        );
    }
    for entry in harness.trace() {
        assert_eq!(
            entry.profile,
            profile("generic-tools", ActionSurfaceProfile::StructuredJson)
        );
    }
    for (index, expected) in expected_actions.iter().enumerate() {
        let TraceOutcome::Action { selection, outcome } = &harness.trace()[index].outcome else {
            panic!("the scripted canonical action should reach a typed action outcome")
        };
        let ActionSelection::Canonical { action } = selection else {
            panic!("ScriptedModel should remain a canonical semantic test double")
        };
        assert_eq!(action, expected);
        if index < expected_actions.len() - 1 {
            let ActionOutcome::Observation(_observation) = outcome else {
                panic!("each non-finish canonical action should produce an observation")
            };
        } else {
            let ActionOutcome::Finish = outcome else {
                panic!("the final canonical action should record explicit completion")
            };
        }
    }

    let contexts = harness.model().contexts();
    assert_eq!(contexts.len(), 4);
    let initial_context = contexts[0].render();
    assert!(initial_context.contains("src/"));
    assert!(initial_context.contains("tests/"));
    assert!(initial_context.contains("Cargo.toml"));
    assert!(!initial_context.contains("src/retry.rs"));
    for index in 0..12 {
        let path = format!("src/generated/module_{index}.rs");
        for context in contexts {
            assert!(!context.render().contains(&path));
        }
    }
}

#[test]
fn step_performs_exactly_one_model_action() {
    let workspace = InMemoryWorkspace::new(
        BTreeMap::from([(
            String::from("src/lib.rs"),
            String::from("pub fn run() {}\n"),
        )]),
        BTreeMap::new(),
    );
    let source = workspace
        .file_ref("src/lib.rs")
        .expect("the seeded source should have an opaque reference");
    let finish = Finish::new(FinishStatus::Blocked, "One read is enough for this test.");
    let model = ScriptedModel::new(vec![
        Action::Read(Read::new(source)),
        Action::Finish(finish.clone()),
    ]);
    let mut harness = AgentHarness::new(
        workspace,
        model,
        UnconstrainedCompiler::new(),
        profile("generic-tools", ActionSurfaceProfile::StructuredJson),
    );

    let first = harness
        .step("Inspect one file.")
        .expect("the read step should execute");

    assert_eq!(first, StepOutcome::Continue);
    assert_eq!(harness.trace().len(), 1);
    assert_eq!(
        harness.trace()[0].constraint_mode,
        ConstraintMode::Unconstrained
    );
    assert_eq!(harness.model().contexts().len(), 1);
    assert_eq!(harness.trace()[0].context, harness.model().contexts()[0]);
    assert_eq!(
        harness.trace()[0].context_digest,
        context_digest(&harness.trace()[0].context)
    );
    assert_eq!(
        harness.trace()[0].workspace_id_before.as_ref(),
        harness.knowledge().workspace_id.as_ref()
    );

    let second = harness
        .step("Inspect one file.")
        .expect("the finish step should execute");

    assert_eq!(second, StepOutcome::Finished(finish));
    assert_eq!(harness.trace().len(), 2);
    assert_eq!(
        harness.trace()[1].constraint_mode,
        ConstraintMode::Unconstrained
    );
    assert_eq!(harness.model().contexts().len(), 2);
    assert_eq!(harness.trace()[1].context, harness.model().contexts()[1]);
    assert_eq!(
        harness.trace()[1].context_digest,
        context_digest(&harness.trace()[1].context)
    );
}

#[test]
fn workspace_view_profiles_change_only_model_context() {
    let files = BTreeMap::from([
        (String::from("Cargo.toml"), String::from("[package]\n")),
        (
            String::from("src/retry.rs"),
            String::from("pub const RETRY_LIMIT: usize = 3;\n"),
        ),
        (
            String::from("tests/retry.rs"),
            String::from("fn retry_limit_is_respected() {}\n"),
        ),
    ]);
    let top_level_workspace =
        InMemoryWorkspace::new(files.clone(), BTreeMap::<String, bool>::new());
    let no_workspace = InMemoryWorkspace::new(files.clone(), BTreeMap::<String, bool>::new());
    let full_workspace = InMemoryWorkspace::new(files, BTreeMap::<String, bool>::new());
    let source = top_level_workspace
        .file_ref("src/retry.rs")
        .expect("the top-level condition should expose the source");
    assert_eq!(
        no_workspace
            .file_ref("src/retry.rs")
            .expect("the no-workspace condition should expose the source"),
        source
    );
    assert_eq!(
        full_workspace
            .file_ref("src/retry.rs")
            .expect("the full-workspace condition should expose the source"),
        source
    );
    let finish = Finish::new(FinishStatus::Blocked, "The context ablation is complete.");
    let actions = vec![
        Action::Read(Read::new(source)),
        Action::Finish(finish.clone()),
    ];
    let top_level_config =
        ContextConfig::new(WorkspaceView::TopLevel, 0, ObservationFormat::Structured);
    let no_workspace_config =
        ContextConfig::new(WorkspaceView::None, 0, ObservationFormat::Structured);
    let full_workspace_config =
        ContextConfig::new(WorkspaceView::Full, 0, ObservationFormat::Structured);
    let mut top_level = AgentHarness::new(
        top_level_workspace,
        ScriptedModel::new(actions.clone()),
        TestingConstraintCompiler::new(),
        contextual_profile(top_level_config.clone()),
    );
    let mut none = AgentHarness::new(
        no_workspace,
        ScriptedModel::new(actions.clone()),
        TestingConstraintCompiler::new(),
        contextual_profile(no_workspace_config.clone()),
    );
    let mut full = AgentHarness::new(
        full_workspace,
        ScriptedModel::new(actions),
        TestingConstraintCompiler::new(),
        contextual_profile(full_workspace_config.clone()),
    );

    assert_eq!(top_level.run("Inspect retry behavior."), Ok(finish.clone()));
    assert_eq!(none.run("Inspect retry behavior."), Ok(finish.clone()));
    assert_eq!(full.run("Inspect retry behavior."), Ok(finish));

    assert_eq!(top_level.profile().context(), &top_level_config);
    assert_eq!(none.profile().context(), &no_workspace_config);
    assert_eq!(full.profile().context(), &full_workspace_config);
    assert_eq!(top_level.trace()[0].profile.context(), &top_level_config);
    assert_eq!(none.trace()[0].profile.context(), &no_workspace_config);
    assert_eq!(full.trace()[0].profile.context(), &full_workspace_config);

    let top_level_contexts = top_level.model().contexts();
    let no_workspace_contexts = none.model().contexts();
    let full_workspace_contexts = full.model().contexts();
    assert_ne!(top_level_contexts[0], no_workspace_contexts[0]);
    assert_ne!(top_level_contexts[0], full_workspace_contexts[0]);
    assert_ne!(no_workspace_contexts[0], full_workspace_contexts[0]);
    for context in [
        &top_level_contexts[1],
        &no_workspace_contexts[1],
        &full_workspace_contexts[1],
    ] {
        assert!(!context.render().contains("pub const RETRY_LIMIT"));
    }

    for (entry, context) in std::iter::zip(top_level.trace(), top_level_contexts) {
        assert_eq!(&entry.context, context);
    }
    for (entry, context) in std::iter::zip(none.trace(), no_workspace_contexts) {
        assert_eq!(&entry.context, context);
    }
    for (entry, context) in std::iter::zip(full.trace(), full_workspace_contexts) {
        assert_eq!(&entry.context, context);
    }

    let mut top_level_contracts = Vec::new();
    for entry in top_level.trace() {
        top_level_contracts.push(&entry.contract);
    }
    let mut no_workspace_contracts = Vec::new();
    for entry in none.trace() {
        no_workspace_contracts.push(&entry.contract);
    }
    let mut full_workspace_contracts = Vec::new();
    for entry in full.trace() {
        full_workspace_contracts.push(&entry.contract);
    }
    assert_eq!(top_level_contracts, no_workspace_contracts);
    assert_eq!(top_level_contracts, full_workspace_contracts);

    let mut top_level_outcomes = Vec::new();
    for entry in top_level.trace() {
        top_level_outcomes.push(&entry.outcome);
    }
    let mut no_workspace_outcomes = Vec::new();
    for entry in none.trace() {
        no_workspace_outcomes.push(&entry.outcome);
    }
    let mut full_workspace_outcomes = Vec::new();
    for entry in full.trace() {
        full_workspace_outcomes.push(&entry.outcome);
    }
    assert_eq!(top_level_outcomes, no_workspace_outcomes);
    assert_eq!(top_level_outcomes, full_workspace_outcomes);
    assert_eq!(top_level.knowledge(), none.knowledge());
    assert_eq!(top_level.knowledge(), full.knowledge());
}

#[test]
fn configured_history_adds_the_previous_read_observation_to_the_next_context() {
    let source_content = "pub const RETRY_LIMIT: usize = 3;\n";
    let workspace = InMemoryWorkspace::new(
        BTreeMap::from([(String::from("src/retry.rs"), String::from(source_content))]),
        BTreeMap::new(),
    );
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source should have an opaque reference");
    let finish = Finish::new(FinishStatus::Blocked, "The read result is visible.");
    let config = ContextConfig::new(WorkspaceView::TopLevel, 1, ObservationFormat::NativeLike);
    let selected_profile = contextual_profile(config.clone());
    let model = ScriptedModel::new(vec![
        Action::Read(Read::new(source)),
        Action::Finish(finish.clone()),
    ]);
    let mut harness = AgentHarness::new(
        workspace,
        model,
        TestingConstraintCompiler::new(),
        selected_profile.clone(),
    );

    assert_eq!(
        harness.step("Inspect retry behavior."),
        Ok(StepOutcome::Continue)
    );
    assert_eq!(
        harness.step("Inspect retry behavior."),
        Ok(StepOutcome::Finished(finish))
    );

    let contexts = harness.model().contexts();
    assert_eq!(contexts.len(), 2);
    assert!(!contexts[0].render().contains(source_content.trim()));
    assert!(contexts[1].render().contains(source_content.trim()));
    assert_eq!(harness.profile().context(), &config);
    assert_eq!(harness.trace()[0].profile, selected_profile);
    assert_eq!(harness.trace()[1].profile, selected_profile);
    assert_eq!(harness.trace()[0].context, contexts[0]);
    assert_eq!(harness.trace()[1].context, contexts[1]);
    assert_eq!(
        harness.trace()[0].workspace_id_before,
        harness.trace()[1].workspace_id_before
    );
}

#[test]
fn raw_model_output_and_successful_lowering_are_traced() {
    let workspace = InMemoryWorkspace::new(
        BTreeMap::from([(
            String::from("src/retry.rs"),
            String::from("pub fn retry() -> bool { false }\n"),
        )]),
        BTreeMap::new(),
    );
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the source should have an opaque reference");
    let output = output(
        ActionPresentation::TypedShell,
        "cat src/retry.rs",
        Some(ModelUsage {
            input_tokens: 37,
            output_tokens: 4,
        }),
    );
    let expected_output = output.clone();
    let model = HybridScriptedModel::new(vec![output]);
    let mut harness = AgentHarness::new(
        workspace,
        model,
        TestingConstraintCompiler::new(),
        profile("generic-shell", ActionSurfaceProfile::HybridTypedShell),
    );

    let result = harness
        .step("Inspect retry behavior.")
        .expect("the typed-shell read should lower and execute");

    assert_eq!(result, StepOutcome::Continue);
    assert_eq!(harness.trace().len(), 1);
    let (traced_output, action, observation) = lowered_observation(&harness.trace()[0]);
    assert_eq!(traced_output, &expected_output);
    assert_eq!(action, &Action::Read(Read::new(source)));
    let Observation::ReadResult(read) = observation else {
        panic!("the lowered read should produce a typed read result")
    };
    assert_eq!(read.snapshot.file, source);
    assert!(
        harness
            .knowledge()
            .file_snapshots
            .contains_key(&(source, read.snapshot.revision.clone()))
    );
}

#[test]
fn different_presentations_reach_equal_canonical_execution() {
    let files = BTreeMap::from([(
        String::from("src/retry.rs"),
        String::from("pub fn retry() -> bool { false }\n"),
    )]);
    let structured_workspace =
        InMemoryWorkspace::new(files.clone(), BTreeMap::<String, bool>::new());
    let hybrid_workspace = InMemoryWorkspace::new(files, BTreeMap::<String, bool>::new());
    let source = structured_workspace
        .file_ref("src/retry.rs")
        .expect("the structured workspace should expose the source");
    assert_eq!(
        hybrid_workspace
            .file_ref("src/retry.rs")
            .expect("the hybrid workspace should expose the source"),
        source
    );
    let read = Action::Read(Read::new(source));
    let read_json = serde_json::to_string(&read).expect("the canonical read should serialize");
    let structured_output = output(ActionPresentation::StructuredJson, read_json, None);
    let hybrid_output = output(ActionPresentation::TypedShell, "cat src/retry.rs", None);
    let mut structured = AgentHarness::new(
        structured_workspace,
        HybridScriptedModel::new(vec![structured_output.clone()]),
        TestingConstraintCompiler::new(),
        profile("generic-tools", ActionSurfaceProfile::StructuredJson),
    );
    let mut hybrid = AgentHarness::new(
        hybrid_workspace,
        HybridScriptedModel::new(vec![hybrid_output.clone()]),
        TestingConstraintCompiler::new(),
        profile("generic-shell", ActionSurfaceProfile::HybridTypedShell),
    );

    assert_eq!(
        structured.step("Inspect retry behavior."),
        Ok(StepOutcome::Continue)
    );
    assert_eq!(
        hybrid.step("Inspect retry behavior."),
        Ok(StepOutcome::Continue)
    );

    let (structured_raw, structured_action, structured_observation) =
        lowered_observation(&structured.trace()[0]);
    let (hybrid_raw, hybrid_action, hybrid_observation) = lowered_observation(&hybrid.trace()[0]);
    assert_eq!(structured_raw, &structured_output);
    assert_eq!(hybrid_raw, &hybrid_output);
    assert_ne!(structured_raw.text, hybrid_raw.text);
    assert_eq!(structured_action, &read);
    assert_eq!(hybrid_action, structured_action);
    assert_eq!(hybrid_observation, structured_observation);
    assert_eq!(hybrid.knowledge(), structured.knowledge());
}

#[test]
fn hybrid_typed_shell_and_structured_actions_complete_one_action_per_turn() {
    let original_source = "pub fn retry() -> bool { false }\n";
    let edited_source = "pub fn retry() -> bool { true }\n";
    let test_name = "tests/retry.rs::retry_passes";
    let workspace = InMemoryWorkspace::new(
        BTreeMap::from([
            (String::from("Cargo.toml"), String::from("[package]\n")),
            (String::from("src/retry.rs"), String::from(original_source)),
            (
                String::from("tests/retry.rs"),
                String::from("fn retry_passes() {}\n"),
            ),
        ]),
        BTreeMap::from([(String::from(test_name), true)]),
    );
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the source should have an opaque reference");
    let retry_test = workspace
        .test_ref(test_name)
        .expect("the discovered test should have an opaque reference");
    let base_revision = workspace
        .current_revision(source)
        .expect("the source revision lookup should succeed")
        .expect("the source should exist");
    let finish = Finish::new(FinishStatus::Fixed, "The typed-shell trajectory passed.");
    let edit = Action::Edit(Edit::new(source, base_revision, "false", "true"));
    let edit_json = serde_json::to_string(&edit).expect("the typed edit should serialize");
    let finish_action = Action::Finish(finish.clone());
    let finish_json =
        serde_json::to_string(&finish_action).expect("the typed finish should serialize");
    let outputs = vec![
        output(ActionPresentation::TypedShell, "cat src/retry.rs", None),
        output(ActionPresentation::StructuredJson, edit_json, None),
        output(
            ActionPresentation::TypedShell,
            "pytest tests/retry.rs::retry_passes",
            None,
        ),
        output(ActionPresentation::StructuredJson, finish_json, None),
    ];
    let expected_outputs = outputs.clone();
    let expected_actions = [
        Action::Read(Read::new(source)),
        edit.clone(),
        Action::RunTests(RunTests::new(vec![retry_test])),
        finish_action.clone(),
    ];
    let model = HybridScriptedModel::new(outputs);
    let mut harness = AgentHarness::new(
        workspace,
        model,
        TestingConstraintCompiler::new(),
        profile("generic-shell", ActionSurfaceProfile::HybridTypedShell),
    );

    let result = harness
        .run("Fix retry behavior through the typed shell surface.")
        .expect("the hybrid trajectory should complete");

    assert_eq!(result, finish);
    assert_eq!(harness.trace().len(), 4);
    for index in 0..3 {
        let TraceOutcome::Action { selection, outcome } = &harness.trace()[index].outcome else {
            panic!("the raw output should lower to one selected action")
        };
        let ActionSelection::Lowered { output, action } = selection else {
            panic!("hybrid model outputs should pass through the lowering boundary")
        };
        assert_eq!(output, &expected_outputs[index]);
        assert_eq!(action, &expected_actions[index]);
        let ActionOutcome::Observation(_observation) = outcome else {
            panic!("each non-finish hybrid action should produce an observation")
        };
    }
    let TraceOutcome::Action { selection, outcome } = &harness.trace()[3].outcome else {
        panic!("the raw finish output should lower to one selected action")
    };
    let ActionSelection::Lowered { output, action } = selection else {
        panic!("the hybrid finish should pass through the lowering boundary")
    };
    assert_eq!(output, &expected_outputs[3]);
    assert_eq!(action, &expected_actions[3]);
    let ActionOutcome::Finish = outcome else {
        panic!("the lowered finish should record explicit completion")
    };
    assert_eq!(
        harness.compiler().history()[0]
            .contract()
            .readable_file_labels
            .get(&source)
            .expect("the command resolver should receive the full file label")
            .as_str(),
        "src/retry.rs"
    );
    assert_eq!(
        harness.compiler().history()[2]
            .contract()
            .runnable_test_labels
            .get(&retry_test)
            .expect("the command resolver should receive the full test label"),
        test_name
    );
    let revision = Revision::new(format!(
        "blake3:{}",
        blake3::hash(edited_source.as_bytes()).to_hex()
    ));
    assert_eq!(
        harness.knowledge().current_revisions.get(&source),
        Some(&revision)
    );
    for entry in harness.trace() {
        assert_eq!(
            entry.profile,
            profile("generic-shell", ActionSurfaceProfile::HybridTypedShell,)
        );
    }
}
