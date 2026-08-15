use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use harness::actions::{Action, ActionKind, Edit, Finish, FinishStatus, Read};
use harness::compiler::TestingConstraint;
use harness::executor::ExecutionError;
use harness::harness::{
    ActionOutcome, ActionSelection, AgentHarness, HarnessError, TraceEntry, TraceOutcome,
};
use harness::model::{
    ActionPresentation, ActionSurfaceProfile, Model, ModelError, ModelGeneration, ModelOutput,
    ModelProfile, ModelSurfaceError, ProfileIdentity, ScriptedModel, StructuredJsonError,
    TypedShellError,
};
use harness::observations::{
    Observation, ReadResult, SearchResult, TestRunResult, WorkspaceObserved,
};
use harness::types::{FileRef, Revision, TestRef};
use harness::workspace::{EditExecutionResult, InMemoryWorkspace, Workspace, WorkspaceError};

#[derive(Clone)]
struct SharedWorkspace {
    inner: Rc<RefCell<InMemoryWorkspace>>,
    mutation_after_read: Rc<RefCell<Option<(FileRef, String)>>>,
    read_failure: Rc<RefCell<Option<&'static str>>>,
}

impl SharedWorkspace {
    fn new(workspace: InMemoryWorkspace) -> Self {
        Self {
            inner: Rc::new(RefCell::new(workspace)),
            mutation_after_read: Rc::new(RefCell::new(None)),
            read_failure: Rc::new(RefCell::new(None)),
        }
    }

    fn handle(&self) -> Rc<RefCell<InMemoryWorkspace>> {
        Rc::clone(&self.inner)
    }

    fn mutate_after_next_read(&self, file: FileRef, content: impl Into<String>) {
        *self.mutation_after_read.borrow_mut() = Some((file, content.into()));
    }

    fn fail_next_read(&self, message: &'static str) {
        *self.read_failure.borrow_mut() = Some(message);
    }
}

impl Workspace for SharedWorkspace {
    fn observe(&mut self) -> Result<WorkspaceObserved, WorkspaceError> {
        self.inner.borrow_mut().observe()
    }

    fn current_revision(&self, file: FileRef) -> Result<Option<Revision>, WorkspaceError> {
        self.inner.borrow().current_revision(file)
    }

    fn read(&self, file: FileRef) -> Result<ReadResult, WorkspaceError> {
        if let Some(message) = self.read_failure.borrow_mut().take() {
            return Err(WorkspaceError::Unsupported(message));
        }
        let result = self.inner.borrow().read(file)?;
        let mutation = self.mutation_after_read.borrow_mut().take();
        if let Some((file, content)) = mutation {
            self.inner.borrow_mut().external_mutate(file, content)?;
        }
        Ok(result)
    }

    fn search(&mut self, query: &str) -> Result<SearchResult, WorkspaceError> {
        self.inner.borrow_mut().search(query)
    }

    fn apply_edit(&mut self, edit: Edit) -> Result<EditExecutionResult, WorkspaceError> {
        self.inner.borrow_mut().apply_edit(edit)
    }

    fn run_tests(&mut self, tests: &[TestRef]) -> Result<TestRunResult, WorkspaceError> {
        self.inner.borrow_mut().run_tests(tests)
    }
}

struct RacingModel {
    actions: VecDeque<Action>,
    workspace: Rc<RefCell<InMemoryWorkspace>>,
    file: FileRef,
    replacement_world: String,
    calls: usize,
}

struct PresentedTextModel {
    output: Option<ModelOutput>,
}

impl PresentedTextModel {
    fn new(presentation: ActionPresentation, text: impl Into<String>) -> Self {
        Self {
            output: Some(ModelOutput {
                presentation,
                text: text.into(),
                usage: None,
            }),
        }
    }
}

impl Model<TestingConstraint> for PresentedTextModel {
    fn generate(
        &mut self,
        _context: &harness::context::ModelContext,
        _constraint: &TestingConstraint,
    ) -> Result<ModelGeneration, ModelError> {
        let Some(output) = self.output.take() else {
            return Err(ModelError::ScriptExhausted);
        };
        Ok(ModelGeneration::Output(output))
    }
}

impl RacingModel {
    fn new(
        actions: Vec<Action>,
        workspace: Rc<RefCell<InMemoryWorkspace>>,
        file: FileRef,
        replacement_world: impl Into<String>,
    ) -> Self {
        Self {
            actions: actions.into(),
            workspace,
            file,
            replacement_world: replacement_world.into(),
            calls: 0,
        }
    }
}

impl Model<TestingConstraint> for RacingModel {
    fn generate(
        &mut self,
        _context: &harness::context::ModelContext,
        _constraint: &TestingConstraint,
    ) -> Result<ModelGeneration, ModelError> {
        self.calls += 1;
        if self.calls == 2 {
            self.workspace
                .borrow_mut()
                .external_mutate(self.file, self.replacement_world.clone())
                .expect("the simulated external actor should mutate a known file");
        }
        let Some(action) = self.actions.pop_front() else {
            panic!("the racing model should have one action for every call")
        };
        Ok(ModelGeneration::Canonical(action))
    }
}

fn canonical_action(entry: &TraceEntry) -> (&Action, &ActionOutcome) {
    let TraceOutcome::Action { selection, outcome } = &entry.outcome else {
        panic!("the trace entry should contain a canonical action outcome")
    };
    let ActionSelection::Canonical { action } = selection else {
        panic!("the scripted model should remain a canonical action source")
    };
    (action, outcome)
}

fn workspace() -> InMemoryWorkspace {
    InMemoryWorkspace::new(
        BTreeMap::from([(
            String::from("src/retry.rs"),
            String::from("pub fn retry() -> bool { false }\n"),
        )]),
        BTreeMap::new(),
    )
}

fn profile(name: &str, action_surface: ActionSurfaceProfile) -> ModelProfile {
    ModelProfile::new(ProfileIdentity::new(name), action_surface)
}

#[test]
fn harness_refreshes_ambient_state_before_each_model_action() {
    let mut workspace = workspace();
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let first_workspace_revision = workspace
        .observe()
        .expect("the initial workspace observation should succeed")
        .workspace_revision;
    let workspace = SharedWorkspace::new(workspace);
    let handle = workspace.handle();
    workspace.mutate_after_next_read(source, "pub fn retry() -> bool { true }\n");
    let finish = Finish::new(FinishStatus::Blocked, "The external world changed.");
    let actions = vec![
        Action::Read(Read::new(source)),
        Action::Finish(finish.clone()),
    ];
    let model = ScriptedModel::new(actions);
    let compiler = harness::compiler::TestingConstraintCompiler::new();
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut harness = AgentHarness::new(workspace, model, compiler, selected_profile.clone());

    let result = harness
        .run("Inspect retry behavior.")
        .expect("blocked finish should remain an explicit valid outcome");

    let current_revision = handle
        .borrow()
        .current_revision(source)
        .expect("the current revision lookup should succeed")
        .expect("the externally changed file should still exist");
    let historical_snapshot = harness
        .knowledge()
        .file_snapshots
        .values()
        .next()
        .expect("the read should preserve its historical snapshot");
    let trace = harness.trace();

    assert_eq!(result, finish);
    assert_ne!(historical_snapshot.revision, current_revision);
    assert_eq!(
        harness.knowledge().current_revisions.get(&source),
        Some(&current_revision)
    );
    assert_eq!(harness.compiler().history().len(), 2);
    assert!(
        harness.compiler().history()[1]
            .contract()
            .editable_files
            .is_empty()
    );
    assert_eq!(
        trace[0].workspace_revision_before,
        Some(first_workspace_revision.clone())
    );
    assert_eq!(
        trace[0].workspace_revision_after,
        Some(first_workspace_revision)
    );
    assert_ne!(
        trace[1].workspace_revision_before,
        trace[0].workspace_revision_before
    );
    assert_eq!(
        trace[1].workspace_revision_before,
        trace[1].workspace_revision_after
    );
    for entry in trace {
        assert_eq!(entry.profile, selected_profile);
    }
}

#[test]
fn invalid_model_action_returns_a_typed_contract_violation_without_side_effects() {
    let workspace = SharedWorkspace::new(workspace());
    let handle = workspace.handle();
    let source = handle
        .borrow()
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let revision = handle
        .borrow()
        .current_revision(source)
        .expect("the current revision lookup should succeed")
        .expect("the seeded file should have a current revision");
    let invalid_edit = Action::Edit(Edit::new(source, revision, "false", "true"));
    let model = ScriptedModel::new(vec![invalid_edit.clone()]);
    let compiler = harness::compiler::TestingConstraintCompiler::new();
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut harness = AgentHarness::new(workspace, model, compiler, selected_profile.clone());

    let error = harness
        .run("Fix retry behavior.")
        .expect_err("an unread file must not be editable even with the testing compiler");

    let HarnessError::ContractViolation { action } = error else {
        panic!("the invalid typed action should report a contract violation")
    };
    let content = handle
        .borrow()
        .read(source)
        .expect("the rejected edit should leave the file readable")
        .snapshot
        .content;
    let trace = harness.trace();
    let (traced_action, outcome) = canonical_action(&trace[0]);

    assert_eq!(action, invalid_edit);
    assert_eq!(traced_action, &invalid_edit);
    assert_eq!(outcome, &ActionOutcome::ContractViolation);
    assert_eq!(content, "pub fn retry() -> bool { false }\n");
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0].profile, selected_profile);
    assert!(!trace[0].contract.allows(traced_action));
    assert_eq!(
        trace[0].workspace_revision_before,
        trace[0].workspace_revision_after
    );
}

#[test]
fn executor_errors_after_action_selection_are_traced_before_returning() {
    let workspace = SharedWorkspace::new(workspace());
    let source = workspace
        .handle()
        .borrow()
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    workspace.fail_next_read("simulated read integration failure");
    let action = Action::Read(Read::new(source));
    let model = ScriptedModel::new(vec![action.clone()]);
    let compiler = harness::compiler::TestingConstraintCompiler::new();
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut harness = AgentHarness::new(workspace, model, compiler, selected_profile.clone());

    let error = harness
        .run("Inspect retry behavior.")
        .expect_err("the simulated adapter failure should stop the loop");

    let expected = ExecutionError::Workspace(WorkspaceError::Unsupported(
        "simulated read integration failure",
    ));
    assert_eq!(error, HarnessError::Execution(expected.clone()));
    assert_eq!(harness.trace().len(), 1);
    let entry = &harness.trace()[0];
    let (traced_action, outcome) = canonical_action(entry);
    assert_eq!(entry.profile, selected_profile);
    assert_eq!(traced_action, &action);
    assert_eq!(outcome, &ActionOutcome::ExecutionError(expected));
    assert_eq!(
        entry.workspace_revision_before,
        entry.workspace_revision_after
    );
}

#[test]
fn stale_executor_observation_is_reduced_and_the_loop_can_continue() {
    let workspace = SharedWorkspace::new(workspace());
    let handle = workspace.handle();
    let source = handle
        .borrow()
        .file_ref("src/retry.rs")
        .expect("the seeded source file should have a reference");
    let revision = handle
        .borrow()
        .current_revision(source)
        .expect("the current revision lookup should succeed")
        .expect("the seeded file should have a current revision");
    let edit = Action::Edit(Edit::new(source, revision.clone(), "false", "true"));
    let finish = Finish::new(
        FinishStatus::Blocked,
        "The edit raced with an external change.",
    );
    let actions = vec![
        Action::Read(Read::new(source)),
        edit.clone(),
        Action::Finish(finish.clone()),
    ];
    let model = RacingModel::new(
        actions.clone(),
        handle,
        source,
        "pub fn retry() -> bool { external_result() }\n",
    );
    let compiler = harness::compiler::TestingConstraintCompiler::new();
    let selected_profile = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut harness = AgentHarness::new(workspace, model, compiler, selected_profile.clone());

    let result = harness
        .run("Fix retry behavior despite concurrent changes.")
        .expect("a stale observation should not terminate the loop");

    let trace = harness.trace();
    let (traced_edit, edit_outcome) = canonical_action(&trace[1]);
    let ActionOutcome::Observation(Observation::StaleRevision(stale)) = edit_outcome else {
        panic!("the raced edit should produce a typed stale-revision observation")
    };
    let (traced_finish_action, finish_outcome) = canonical_action(&trace[2]);
    let Action::Finish(traced_finish) = traced_finish_action else {
        panic!("the following iteration should preserve typed completion")
    };

    assert_eq!(result, finish);
    assert_eq!(stale.file, source);
    assert_eq!(stale.expected_revision, revision);
    assert_ne!(stale.actual_revision.as_ref(), Some(&revision));
    assert_eq!(traced_finish, &finish);
    assert_eq!(traced_edit, &edit);
    assert_eq!(finish_outcome, &ActionOutcome::Finish);
    assert!(
        harness
            .knowledge()
            .file_snapshots
            .contains_key(&(source, revision))
    );
    assert_eq!(
        harness.knowledge().current_revisions.get(&source),
        stale.actual_revision.as_ref()
    );
    assert!(
        harness.compiler().history()[2]
            .contract()
            .editable_files
            .is_empty()
    );

    for (index, step) in trace.iter().enumerate() {
        assert_eq!(step.iteration, index + 1);
        assert!(!step.context_digest.is_empty());
        assert!(step.context_summary.contains("concurrent changes"));
        assert_eq!(&step.profile, &selected_profile);
        assert_eq!(
            &step.contract,
            harness.compiler().history()[index].contract()
        );
        let (action, _outcome) = canonical_action(step);
        assert_eq!(action, &actions[index]);
        assert!(step.workspace_revision_before.is_some());
        assert!(step.workspace_revision_after.is_some());
    }
}

#[test]
fn malformed_model_output_is_traced_before_executor_dispatch() {
    let workspace = SharedWorkspace::new(workspace());
    let handle = workspace.handle();
    let source = handle
        .borrow()
        .file_ref("src/retry.rs")
        .expect("the seeded source should have a reference");
    let expected_output = ModelOutput {
        presentation: ActionPresentation::StructuredJson,
        text: String::from("{"),
        usage: None,
    };
    let model = PresentedTextModel::new(expected_output.presentation, expected_output.text.clone());
    let compiler = harness::compiler::TestingConstraintCompiler::new();
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut harness = AgentHarness::new(workspace, model, compiler, selected_profile.clone());

    let error = harness
        .step("Inspect retry behavior.")
        .expect_err("malformed output must fail before execution");

    let HarnessError::Lowering(
        expected_error @ ModelSurfaceError::StructuredJson {
            error: StructuredJsonError::MalformedJson { .. },
        },
    ) = error
    else {
        panic!("malformed JSON should be classified as a lowering failure")
    };
    assert_eq!(harness.trace().len(), 1);
    let TraceOutcome::LoweringFailure {
        output,
        error: traced_error,
    } = &harness.trace()[0].outcome
    else {
        panic!("malformed model output should be recorded in the trace")
    };
    assert_eq!(output, &expected_output);
    assert_eq!(traced_error, &expected_error);
    assert_eq!(harness.trace()[0].profile, selected_profile);
    assert_eq!(harness.compiler().history()[0].profile(), &selected_profile);
    assert!(harness.knowledge().file_snapshots.is_empty());
    assert!(harness.knowledge().test_runs.is_empty());
    assert_eq!(
        handle
            .borrow()
            .read(source)
            .expect("malformed output should leave the source unchanged")
            .snapshot
            .content,
        "pub fn retry() -> bool { false }\n"
    );
}

#[test]
fn model_generation_failure_is_traced_before_executor_dispatch() {
    let workspace = SharedWorkspace::new(workspace());
    let handle = workspace.handle();
    let source = handle
        .borrow()
        .file_ref("src/retry.rs")
        .expect("the seeded source should have a reference");
    let model = PresentedTextModel { output: None };
    let compiler = harness::compiler::TestingConstraintCompiler::new();
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut harness = AgentHarness::new(workspace, model, compiler, selected_profile.clone());

    let error = harness
        .step("Inspect retry behavior.")
        .expect_err("model exhaustion must fail before execution");

    assert_eq!(error, HarnessError::Model(ModelError::ScriptExhausted));
    assert_eq!(harness.trace().len(), 1);
    assert_eq!(
        harness.trace()[0].outcome,
        TraceOutcome::ModelFailure {
            error: ModelError::ScriptExhausted,
        }
    );
    assert_eq!(harness.trace()[0].profile, selected_profile);
    assert_eq!(harness.compiler().history()[0].profile(), &selected_profile);
    assert!(harness.knowledge().file_snapshots.is_empty());
    assert!(harness.knowledge().test_runs.is_empty());
    assert_eq!(
        handle
            .borrow()
            .read(source)
            .expect("model failure should leave the source unchanged")
            .snapshot
            .content,
        "pub fn retry() -> bool { false }\n"
    );
}

#[test]
fn invalid_typed_shell_output_is_rejected_before_executor_dispatch() {
    let workspace = SharedWorkspace::new(workspace());
    let handle = workspace.handle();
    let source = handle
        .borrow()
        .file_ref("src/retry.rs")
        .expect("the seeded source should have a reference");
    let expected_output = ModelOutput {
        presentation: ActionPresentation::TypedShell,
        text: String::from("cat src/missing.rs"),
        usage: None,
    };
    let model = PresentedTextModel::new(expected_output.presentation, expected_output.text.clone());
    let compiler = harness::compiler::TestingConstraintCompiler::new();
    let selected_profile = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut harness = AgentHarness::new(workspace, model, compiler, selected_profile.clone());

    let error = harness
        .step("Inspect retry behavior.")
        .expect_err("an unknown command path must fail before execution");

    let expected_error = ModelSurfaceError::TypedShell {
        error: TypedShellError::UnknownFileLabel {
            label: String::from("src/missing.rs"),
        },
    };
    assert_eq!(error, HarnessError::Lowering(expected_error.clone()));
    assert_eq!(harness.trace().len(), 1);
    assert_eq!(
        harness.trace()[0].outcome,
        TraceOutcome::LoweringFailure {
            output: expected_output,
            error: expected_error,
        }
    );
    assert_eq!(harness.trace()[0].profile, selected_profile);
    assert_eq!(harness.compiler().history()[0].profile(), &selected_profile);
    assert!(harness.knowledge().file_snapshots.is_empty());
    assert!(harness.knowledge().test_runs.is_empty());
    assert_eq!(
        handle
            .borrow()
            .read(source)
            .expect("the invalid output should leave the source unchanged")
            .snapshot
            .content,
        "pub fn retry() -> bool { false }\n"
    );
}

#[test]
fn hybrid_json_read_is_rejected_before_executor_dispatch() {
    let workspace = SharedWorkspace::new(workspace());
    let handle = workspace.handle();
    let source = handle
        .borrow()
        .file_ref("src/retry.rs")
        .expect("the seeded source should have a reference");
    let output = serde_json::to_string(&Action::Read(Read::new(source)))
        .expect("the typed read should serialize");
    let expected_output = ModelOutput {
        presentation: ActionPresentation::StructuredJson,
        text: output,
        usage: None,
    };
    let model = PresentedTextModel::new(expected_output.presentation, expected_output.text.clone());
    let compiler = harness::compiler::TestingConstraintCompiler::new();
    let selected_profile = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut harness = AgentHarness::new(workspace, model, compiler, selected_profile.clone());

    let error = harness
        .step("Inspect retry behavior.")
        .expect_err("hybrid reads must use the profile's typed-shell presentation");

    let expected_error = ModelSurfaceError::PresentationMismatch {
        action_kind: ActionKind::Read,
        expected: ActionPresentation::TypedShell,
        actual: ActionPresentation::StructuredJson,
    };
    assert_eq!(error, HarnessError::Lowering(expected_error.clone()));
    assert_eq!(harness.trace().len(), 1);
    assert_eq!(
        harness.trace()[0].outcome,
        TraceOutcome::LoweringFailure {
            output: expected_output,
            error: expected_error,
        }
    );
    assert_eq!(harness.trace()[0].profile, selected_profile);
    assert_eq!(harness.compiler().history()[0].profile(), &selected_profile);
    assert!(harness.knowledge().file_snapshots.is_empty());
    assert!(harness.knowledge().test_runs.is_empty());
    assert_eq!(
        handle
            .borrow()
            .read(source)
            .expect("the rejected presentation should leave the source unchanged")
            .snapshot
            .content,
        "pub fn retry() -> bool { false }\n"
    );
}

#[test]
fn structured_profile_shell_read_is_rejected_before_executor_dispatch() {
    let workspace = SharedWorkspace::new(workspace());
    let handle = workspace.handle();
    let source = handle
        .borrow()
        .file_ref("src/retry.rs")
        .expect("the seeded source should have a reference");
    let expected_output = ModelOutput {
        presentation: ActionPresentation::TypedShell,
        text: String::from("cat src/retry.rs"),
        usage: None,
    };
    let model = PresentedTextModel::new(expected_output.presentation, expected_output.text.clone());
    let compiler = harness::compiler::TestingConstraintCompiler::new();
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut harness = AgentHarness::new(workspace, model, compiler, selected_profile.clone());

    let error = harness
        .step("Inspect retry behavior.")
        .expect_err("structured profiles must reject typed-shell reads");

    let expected_error = ModelSurfaceError::PresentationMismatch {
        action_kind: ActionKind::Read,
        expected: ActionPresentation::StructuredJson,
        actual: ActionPresentation::TypedShell,
    };
    assert_eq!(error, HarnessError::Lowering(expected_error.clone()));
    assert_eq!(harness.trace().len(), 1);
    assert_eq!(
        harness.trace()[0].outcome,
        TraceOutcome::LoweringFailure {
            output: expected_output,
            error: expected_error,
        }
    );
    assert_eq!(harness.trace()[0].profile, selected_profile);
    assert_eq!(harness.compiler().history()[0].profile(), &selected_profile);
    assert!(harness.knowledge().file_snapshots.is_empty());
    assert!(harness.knowledge().test_runs.is_empty());
    assert_eq!(
        handle
            .borrow()
            .read(source)
            .expect("the rejected presentation should leave the source unchanged")
            .snapshot
            .content,
        "pub fn retry() -> bool { false }\n"
    );
}
