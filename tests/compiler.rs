use std::collections::{BTreeMap, BTreeSet};

use harness::actions::{Action, ActionKind, Edit, Finish, FinishStatus, Read, RunTests, Search};
use harness::compiler::{
    CompiledConstraint, CompilerError, ConstraintCompiler, ConstraintMode,
    DotTxtConstraintCompiler, StaticSchemaCompiler, TestingConstraint, TestingConstraintCompiler,
    UnconstrainedCompiler,
};
use harness::context::{ContextConfig, ModelContext, project_context};
use harness::contract::{
    ActionContract, ActionSpaceRefinement, EditFileDomain, EffectiveActionContract,
    PolicyResolution, ReadConstraints, Selection, ToolRule, resolve_refinement,
};
use harness::knowledge::KnowledgeState;
use harness::model::{
    ActionPresentation, ActionSurfaceProfile, CompiledActionSurface, Model, ModelEmission,
    ModelError, ModelGeneration, ModelOutput, ModelProfile, ModelSurfaceError, ProfileIdentity,
    ScriptedModel, StructuredJsonCodec, StructuredJsonError, SurfaceCall, SurfaceCallError,
    TypedShellCodec, TypedShellError,
};
use harness::types::{FileId, FileRef, FileSnapshot, RelativePath, Revision, TestId, TestRef};

fn contract(file: FileRef, can_search: bool) -> ActionContract {
    ActionContract {
        readable_files: vec![file],
        readable_file_labels: BTreeMap::from([(file, RelativePath::new("src/retry.rs"))]),
        editable_files: BTreeMap::new(),
        runnable_tests: Vec::new(),
        runnable_test_labels: BTreeMap::new(),
        finish_statuses: vec![FinishStatus::NoChangeRequired, FinishStatus::Blocked],
        can_search,
    }
}

fn typed_shell_contract() -> (ActionContract, FileRef, FileRef, TestRef, TestRef) {
    let source = FileRef::new(FileId::new(7));
    let quoted_source = FileRef::new(FileId::new(8));
    let retry_test = TestRef::new(TestId::new(3));
    let quoted_test = TestRef::new(TestId::new(4));
    let contract = ActionContract {
        readable_files: vec![source, quoted_source],
        readable_file_labels: BTreeMap::from([
            (source, RelativePath::new("src/retry.rs")),
            (quoted_source, RelativePath::new("src/owner's retry.rs")),
        ]),
        editable_files: BTreeMap::new(),
        runnable_tests: vec![retry_test, quoted_test],
        runnable_test_labels: BTreeMap::from([
            (retry_test, String::from("tests/retry.rs::retry_passes")),
            (
                quoted_test,
                String::from("tests/owner's retry.rs::case[param value]"),
            ),
        ]),
        finish_statuses: vec![FinishStatus::NoChangeRequired, FinishStatus::Blocked],
        can_search: true,
    };
    (contract, source, quoted_source, retry_test, quoted_test)
}

fn structured_json_contract() -> (ActionContract, FileRef, TestRef, Revision) {
    let file = FileRef::new(FileId::new(7));
    let test = TestRef::new(TestId::new(3));
    let revision = Revision::new("rev_42");
    let snapshot = FileSnapshot::new(file, revision.clone(), "pub fn retry() -> bool { false }\n");
    let contract = ActionContract {
        readable_files: vec![file],
        readable_file_labels: BTreeMap::from([(file, RelativePath::new("src/retry.rs"))]),
        editable_files: BTreeMap::from([(
            file,
            EditFileDomain {
                revision: revision.clone(),
                snapshot,
            },
        )]),
        runnable_tests: vec![test],
        runnable_test_labels: BTreeMap::from([(
            test,
            String::from("tests/retry.rs::retry_passes"),
        )]),
        finish_statuses: vec![
            FinishStatus::Fixed,
            FinishStatus::NoChangeRequired,
            FinishStatus::Blocked,
        ],
        can_search: true,
    };
    (contract, file, test, revision)
}

fn profile(name: &str, action_surface: ActionSurfaceProfile) -> ModelProfile {
    ModelProfile::new(ProfileIdentity::new(name), action_surface)
}

fn compile<C>(compiler: &mut C, profile: &ModelProfile, contract: &ActionContract) -> C::Compiled
where
    C: ConstraintCompiler,
{
    let contract = effective_contract(contract, ActionSpaceRefinement::default());
    compiler
        .compile(profile, &contract)
        .expect("the testing compiler should compile the effective contract")
}

fn effective_contract(
    semantic: &ActionContract,
    refinement: ActionSpaceRefinement,
) -> EffectiveActionContract {
    let PolicyResolution {
        semantic: _semantic,
        refinement: _refinement,
        effective,
    } = resolve_refinement(semantic, &refinement).expect("the test refinement should resolve");
    effective
}

fn compile_effective<C>(
    compiler: &mut C,
    profile: &ModelProfile,
    contract: &EffectiveActionContract,
) -> C::Compiled
where
    C: ConstraintCompiler,
{
    compiler
        .compile(profile, contract)
        .expect("the testing compiler should compile the effective contract")
}

fn structured_codec(contract: &ActionContract) -> StructuredJsonCodec {
    let contract = effective_contract(contract, ActionSpaceRefinement::default());
    StructuredJsonCodec::new(&contract)
}

fn typed_shell_codec(contract: &ActionContract) -> Result<TypedShellCodec, TypedShellError> {
    let contract = effective_contract(contract, ActionSpaceRefinement::default());
    TypedShellCodec::new(&contract)
}

fn generate<M>(
    model: &mut M,
    context: &ModelContext,
    constraint: &TestingConstraint,
) -> Result<ModelGeneration, ModelError>
where
    M: Model<TestingConstraint>,
{
    model.generate(context, constraint)
}

fn surface_call(name: &str, arguments_json: &str) -> ModelOutput {
    ModelOutput {
        emission: ModelEmission::Call(SurfaceCall {
            name: String::from(name),
            arguments_json: String::from(arguments_json),
            call_id: None,
        }),
        usage: None,
        timing: None,
    }
}

#[test]
fn constraint_mode_is_owned_by_the_compiler_not_the_profile() {
    let profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let unconstrained = UnconstrainedCompiler::new();
    let static_schema = StaticSchemaCompiler::new();
    let dynamic = DotTxtConstraintCompiler::new();

    assert_eq!(unconstrained.mode(), ConstraintMode::Unconstrained);
    assert_eq!(static_schema.mode(), ConstraintMode::Static);
    assert_eq!(dynamic.mode(), ConstraintMode::Dynamic);
    assert_eq!(profile.identity().as_str(), "generic-tools");
}

#[test]
fn unconstrained_compilation_retains_the_exact_defensive_surface() {
    let (contract, file, _test, _revision) = structured_json_contract();
    let contract = effective_contract(&contract, ActionSpaceRefinement::default());
    let profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut compiler = UnconstrainedCompiler::new();

    let compiled = compiler
        .compile(&profile, &contract)
        .expect("the no-generation-constraint baseline should resolve lowering");

    assert_eq!(compiled.mode(), ConstraintMode::Unconstrained);
    assert_eq!(compiled.surface().profile(), &profile);
    assert_eq!(compiled.surface().contract(), &contract);
    let output = r#"{"tool":"read","arguments":{"file":"file_7"}}"#;
    assert_eq!(
        compiled
            .surface()
            .lower(ActionPresentation::StructuredJson, output)
            .expect("valid output should lower through the defensive surface"),
        Action::Read(Read::new(file))
    );
}

#[test]
fn testing_and_unconstrained_compilers_retain_the_normalized_effective_contract() {
    let (semantic, _file, _test, _revision) = structured_json_contract();
    let effective = effective_contract(&semantic, ActionSpaceRefinement::default());
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut testing_compiler = TestingConstraintCompiler::new();
    let mut unconstrained_compiler = UnconstrainedCompiler::new();

    let testing = compile_effective(&mut testing_compiler, &selected_profile, &effective);
    let unconstrained =
        compile_effective(&mut unconstrained_compiler, &selected_profile, &effective);

    assert_eq!(testing.surface().contract(), &effective);
    assert_eq!(unconstrained.surface().contract(), &effective);
    assert_eq!(testing_compiler.history(), &[testing]);
}

#[test]
fn structured_json_codec_rejects_a_tool_disabled_by_the_effective_contract() {
    let (semantic, file, _test, _revision) = structured_json_contract();
    let refinement = ActionSpaceRefinement {
        read: ToolRule::Disabled,
        ..ActionSpaceRefinement::default()
    };
    let effective = effective_contract(&semantic, refinement);
    let codec = StructuredJsonCodec::new(&effective);
    let action = Action::Read(Read::new(file));

    assert_eq!(
        codec.decode(r#"{"tool":"read","arguments":{"file":"file_7"}}"#),
        Err(StructuredJsonError::ContractViolation {
            action: action.clone(),
        })
    );
    assert_eq!(
        codec.encode(&action),
        Err(StructuredJsonError::ContractViolation { action })
    );
}

#[test]
fn typed_shell_codec_rejects_arguments_narrowed_by_the_effective_contract() {
    let (semantic, source, quoted_source, _retry_test, _quoted_test) = typed_shell_contract();
    let refinement = ActionSpaceRefinement {
        read: ToolRule::Refine(ReadConstraints {
            files: Selection::Only(BTreeSet::from([source])),
        }),
        ..ActionSpaceRefinement::default()
    };
    let effective = effective_contract(&semantic, refinement);
    let codec = TypedShellCodec::new(&effective)
        .expect("the effective contract should retain the selected file label");
    let narrowed_action = Action::Read(Read::new(quoted_source));

    assert_eq!(
        codec.decode("cat 'src/owner'\\''s retry.rs'"),
        Err(TypedShellError::UnknownFileLabel {
            label: String::from("src/owner's retry.rs"),
        })
    );
    assert_eq!(
        codec.encode(&narrowed_action),
        Err(TypedShellError::ContractViolation {
            action: narrowed_action,
        })
    );
}

#[test]
fn effective_codec_keeps_the_exact_turn_labels_after_semantic_state_changes() {
    let (mut semantic, source, _quoted_source, _retry_test, _quoted_test) = typed_shell_contract();
    let effective = effective_contract(&semantic, ActionSpaceRefinement::default());
    let codec = TypedShellCodec::new(&effective)
        .expect("the effective turn should compile an owned label resolver");
    let new_file = FileRef::new(FileId::new(99));
    semantic.readable_files = vec![new_file];
    semantic.readable_file_labels = BTreeMap::from([(new_file, RelativePath::new("src/new.rs"))]);

    assert_eq!(
        codec.decode("cat src/retry.rs"),
        Ok(Action::Read(Read::new(source)))
    );
    assert_eq!(
        codec.decode("cat src/new.rs"),
        Err(TypedShellError::UnknownFileLabel {
            label: String::from("src/new.rs"),
        })
    );
}

#[test]
fn provider_calls_lower_human_labels_through_the_exact_turn_surface() {
    let (contract, file, test, revision) = structured_json_contract();
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut compiler = UnconstrainedCompiler::new();
    let compiled = compile(&mut compiler, &selected_profile, &contract);
    let cases = [
        (
            surface_call("read", r#"{"file":"src/retry.rs"}"#),
            Action::Read(Read::new(file)),
        ),
        (
            surface_call("search", r#"{"query":"retry"}"#),
            Action::Search(Search::new("retry")),
        ),
        (
            surface_call(
                "edit",
                r#"{"file":"src/retry.rs","base_revision":"rev_42","search":"false","replacement":"true"}"#,
            ),
            Action::Edit(Edit::new(file, revision, "false", "true")),
        ),
        (
            surface_call("run_tests", r#"{"tests":["tests/retry.rs::retry_passes"]}"#),
            Action::RunTests(RunTests::new(vec![test])),
        ),
        (
            surface_call(
                "finish",
                r#"{"status":"fixed","summary":"Retry is fixed."}"#,
            ),
            Action::Finish(Finish::new(FinishStatus::Fixed, "Retry is fixed.")),
        ),
    ];

    for (output, expected) in cases {
        assert_eq!(compiled.surface().lower_output(&output), Ok(expected));
    }
}

#[test]
fn provider_call_labels_cannot_mint_authoritative_references() {
    let (contract, _file, _test, _revision) = structured_json_contract();
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut compiler = UnconstrainedCompiler::new();
    let compiled = compile(&mut compiler, &selected_profile, &contract);
    let output = surface_call("read", r#"{"file":"src/missing.rs"}"#);

    assert_eq!(
        compiled.surface().lower_output(&output),
        Err(ModelSurfaceError::SurfaceCall {
            error: SurfaceCallError::UnknownFileLabel {
                label: String::from("src/missing.rs"),
            },
        })
    );
}

#[test]
fn provider_calls_reject_unknown_actions_and_malformed_arguments() {
    let (contract, _file, _test, _revision) = structured_json_contract();
    let selected_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut compiler = UnconstrainedCompiler::new();
    let compiled = compile(&mut compiler, &selected_profile, &contract);

    assert_eq!(
        compiled
            .surface()
            .lower_output(&surface_call("delete", r#"{"file":"src/retry.rs"}"#)),
        Err(ModelSurfaceError::SurfaceCall {
            error: SurfaceCallError::UnknownAction {
                name: String::from("delete"),
            },
        })
    );
    let error = compiled
        .surface()
        .lower_output(&surface_call("read", r#"{"file":7}"#))
        .expect_err("the provider argument types must remain structural");
    let ModelSurfaceError::SurfaceCall { error } = error else {
        panic!("provider-call failures must retain their boundary")
    };
    let SurfaceCallError::MalformedArguments { action, message } = error else {
        panic!("the invalid argument JSON should be reported as malformed")
    };
    assert_eq!(action, "read");
    assert!(!message.is_empty());
}

#[test]
fn unsupported_constraint_modes_fail_without_emulating_generation_constraints() {
    let (contract, _file, _test, _revision) = structured_json_contract();
    let contract = effective_contract(&contract, ActionSpaceRefinement::default());
    let profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut static_schema = StaticSchemaCompiler::new();
    let mut dynamic = DotTxtConstraintCompiler::new();

    assert_eq!(
        static_schema
            .compile(&profile, &contract)
            .expect_err("static syntax constraints require a real decoder integration"),
        CompilerError::Unsupported {
            integration: "static schema constraint compiler",
        }
    );
    assert_eq!(
        dynamic
            .compile(&profile, &contract)
            .expect_err("dynamic domains require the real .txt compiler"),
        CompilerError::Unsupported {
            integration: ".txt constraint compiler",
        }
    );
}

#[test]
fn unconstrained_output_still_receives_syntax_and_runtime_domain_validation() {
    let (contract, _file, _test, _revision) = structured_json_contract();
    let profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut compiler = UnconstrainedCompiler::new();
    let compiled = compile(&mut compiler, &profile, &contract);

    let unknown = FileRef::new(FileId::new(999));
    let error = compiled
        .surface()
        .lower(
            ActionPresentation::StructuredJson,
            r#"{"tool":"read","arguments":{"file":"file_999"}}"#,
        )
        .expect_err("unknown references must fail defensive lowering");
    assert_eq!(
        error,
        ModelSurfaceError::StructuredJson {
            error: StructuredJsonError::ContractViolation {
                action: Action::Read(Read::new(unknown)),
            },
        }
    );

    let error = compiled
        .surface()
        .lower(ActionPresentation::StructuredJson, "not-json")
        .expect_err("malformed output must remain a syntax failure");
    match error {
        ModelSurfaceError::StructuredJson { error } => match error {
            StructuredJsonError::MalformedJson { message } => assert!(!message.is_empty()),
            StructuredJsonError::SerializationFailed { message: _message } => {
                panic!("malformed input must not be a serialization failure")
            }
            StructuredJsonError::NonCanonicalJson => {
                panic!("malformed input must not reach canonicalization")
            }
            StructuredJsonError::ContractViolation { action: _action } => {
                panic!("malformed input must not reach contract validation")
            }
        },
        ModelSurfaceError::TypedShell { error: _error } => {
            panic!("structured input must not produce a typed-shell error")
        }
        ModelSurfaceError::SurfaceCall { error: _error } => {
            panic!("structured text must not produce a provider-call error")
        }
        ModelSurfaceError::PresentationMismatch {
            action_kind: _action_kind,
            expected: _expected,
            actual: _actual,
        } => panic!("structured input must not produce a presentation mismatch"),
    }
}

#[test]
fn testing_compiler_clones_profiles_and_contracts_into_exact_turn_history() {
    let file = FileRef::new(FileId::new(7));
    let first = contract(file, true);
    let second = contract(file, false);
    let structured = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let shell = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut compiler = TestingConstraintCompiler::new();

    let first_compiled = compile(&mut compiler, &structured, &first);
    let second_compiled = compile(&mut compiler, &shell, &second);
    let first = effective_contract(&first, ActionSpaceRefinement::default());
    let second = effective_contract(&second, ActionSpaceRefinement::default());

    assert_eq!(first_compiled.profile(), &structured);
    assert_eq!(first_compiled.contract(), &first);
    assert!(matches!(
        first_compiled.surface().action_surface(),
        CompiledActionSurface::StructuredJson { .. }
    ));
    assert_eq!(second_compiled.profile(), &shell);
    assert_eq!(second_compiled.contract(), &second);
    assert!(matches!(
        second_compiled.surface().action_surface(),
        CompiledActionSurface::HybridTypedShell { .. }
    ));
    assert_eq!(
        compiler.history(),
        &[first_compiled.clone(), second_compiled.clone()]
    );
}

#[test]
fn profile_choice_does_not_change_the_semantic_action_contract() {
    let file = FileRef::new(FileId::new(7));
    let contract = contract(file, true);
    let structured = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let shell = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut compiler = TestingConstraintCompiler::new();

    let structured = compile(&mut compiler, &structured, &contract);
    let shell = compile(&mut compiler, &shell, &contract);
    let contract = effective_contract(&contract, ActionSpaceRefinement::default());

    assert_eq!(structured.contract(), shell.contract());
    assert_eq!(structured.contract(), &contract);
}

#[test]
fn profile_presets_choose_one_presentation_for_every_canonical_action_kind() {
    let cases = [
        (
            ActionKind::Read,
            ActionPresentation::StructuredJson,
            ActionPresentation::TypedShell,
        ),
        (
            ActionKind::Search,
            ActionPresentation::StructuredJson,
            ActionPresentation::TypedShell,
        ),
        (
            ActionKind::Edit,
            ActionPresentation::StructuredJson,
            ActionPresentation::StructuredJson,
        ),
        (
            ActionKind::RunTests,
            ActionPresentation::StructuredJson,
            ActionPresentation::TypedShell,
        ),
        (
            ActionKind::Finish,
            ActionPresentation::StructuredJson,
            ActionPresentation::StructuredJson,
        ),
    ];

    for (kind, structured, hybrid) in cases {
        assert_eq!(
            ActionSurfaceProfile::StructuredJson.presentation_for(kind),
            structured
        );
        assert_eq!(
            ActionSurfaceProfile::HybridTypedShell.presentation_for(kind),
            hybrid
        );
    }
}

#[test]
fn compiled_surfaces_lower_every_profile_action_to_the_canonical_algebra() {
    let (contract, file, test, revision) = structured_json_contract();
    let structured_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let hybrid_profile = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut compiler = TestingConstraintCompiler::new();
    let structured = compile(&mut compiler, &structured_profile, &contract);
    let hybrid = compile(&mut compiler, &hybrid_profile, &contract);
    let read = Action::Read(Read::new(file));
    let search = Action::Search(Search::new("retry"));
    let edit = Action::Edit(Edit::new(file, revision, "false", "true"));
    let tests = Action::RunTests(RunTests::new(vec![test]));
    let finish = Action::Finish(Finish::new(FinishStatus::Fixed, "Retry is fixed."));
    let structured_cases = [
        (
            r#"{"tool":"read","arguments":{"file":"file_7"}}"#,
            read.clone(),
        ),
        (
            r#"{"tool":"search","arguments":{"query":"retry"}}"#,
            search.clone(),
        ),
        (
            r#"{"tool":"edit","arguments":{"file":"file_7","base_revision":"rev_42","search":"false","replacement":"true"}}"#,
            edit.clone(),
        ),
        (
            r#"{"tool":"run_tests","arguments":{"tests":["test_3"]}}"#,
            tests.clone(),
        ),
        (
            r#"{"tool":"finish","arguments":{"status":"fixed","summary":"Retry is fixed."}}"#,
            finish.clone(),
        ),
    ];

    for (output, expected) in structured_cases {
        assert_eq!(
            structured
                .surface()
                .lower(ActionPresentation::StructuredJson, output),
            Ok(expected)
        );
    }

    let hybrid_cases = [
        (ActionPresentation::TypedShell, "cat src/retry.rs", read),
        (ActionPresentation::TypedShell, "rg retry", search),
        (
            ActionPresentation::StructuredJson,
            r#"{"tool":"edit","arguments":{"file":"file_7","base_revision":"rev_42","search":"false","replacement":"true"}}"#,
            edit,
        ),
        (
            ActionPresentation::TypedShell,
            "pytest tests/retry.rs::retry_passes",
            tests,
        ),
        (
            ActionPresentation::StructuredJson,
            r#"{"tool":"finish","arguments":{"status":"fixed","summary":"Retry is fixed."}}"#,
            finish,
        ),
    ];

    for (presentation, output, expected) in hybrid_cases {
        assert_eq!(hybrid.surface().lower(presentation, output), Ok(expected));
    }
}

#[test]
fn compiled_surface_rejects_a_valid_action_through_the_wrong_presentation() {
    let (contract, _file, _test, _revision) = structured_json_contract();
    let profile = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut compiler = TestingConstraintCompiler::new();
    let compiled = compile(&mut compiler, &profile, &contract);

    assert_eq!(
        compiled.surface().lower(
            ActionPresentation::StructuredJson,
            r#"{"tool":"read","arguments":{"file":"file_7"}}"#,
        ),
        Err(ModelSurfaceError::PresentationMismatch {
            action_kind: ActionKind::Read,
            expected: ActionPresentation::TypedShell,
            actual: ActionPresentation::StructuredJson,
        })
    );
}

#[test]
fn different_profile_presentations_lower_to_the_same_canonical_action() {
    let (contract, file, _test, _revision) = structured_json_contract();
    let structured_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let hybrid_profile = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut compiler = TestingConstraintCompiler::new();
    let structured = compile(&mut compiler, &structured_profile, &contract);
    let hybrid = compile(&mut compiler, &hybrid_profile, &contract);

    let structured = structured.surface().lower(
        ActionPresentation::StructuredJson,
        r#"{"tool":"read","arguments":{"file":"file_7"}}"#,
    );
    let hybrid = hybrid
        .surface()
        .lower(ActionPresentation::TypedShell, "cat src/retry.rs");

    assert_eq!(structured, Ok(Action::Read(Read::new(file))));
    assert_eq!(hybrid, structured);
}

#[test]
fn compiled_lowering_retains_the_exact_turn_contract_and_label_resolver() {
    let (mut contract, old_file, _test, _revision) = structured_json_contract();
    let structured_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let hybrid_profile = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut compiler = TestingConstraintCompiler::new();
    let structured = compile(&mut compiler, &structured_profile, &contract);
    let hybrid = compile(&mut compiler, &hybrid_profile, &contract);
    let new_file = FileRef::new(FileId::new(99));
    contract.readable_files = vec![new_file];
    contract.readable_file_labels = BTreeMap::from([(new_file, RelativePath::new("src/retry.rs"))]);

    assert_eq!(
        structured.surface().lower(
            ActionPresentation::StructuredJson,
            r#"{"tool":"read","arguments":{"file":"file_7"}}"#,
        ),
        Ok(Action::Read(Read::new(old_file)))
    );
    assert_eq!(
        hybrid
            .surface()
            .lower(ActionPresentation::TypedShell, "cat src/retry.rs"),
        Ok(Action::Read(Read::new(old_file)))
    );
    assert_eq!(
        structured
            .contract()
            .read
            .as_ref()
            .expect("read should remain visible")
            .files,
        vec![old_file]
    );
    assert_eq!(
        hybrid
            .contract()
            .read
            .as_ref()
            .expect("read should remain visible")
            .files,
        vec![old_file]
    );
}

#[test]
fn compiled_profile_surface_changes_only_the_model_facing_action_language() {
    let (contract, file, test, _revision) = structured_json_contract();
    let read = Action::Read(Read::new(file));
    let tests = Action::RunTests(RunTests::new(vec![test]));
    let structured_profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let hybrid_profile = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut compiler = TestingConstraintCompiler::new();
    let structured = compile(&mut compiler, &structured_profile, &contract);
    let hybrid = compile(&mut compiler, &hybrid_profile, &contract);

    let CompiledActionSurface::StructuredJson { codec } = structured.surface().action_surface()
    else {
        panic!("the structured profile should compile its JSON codec")
    };
    assert_eq!(
        codec.encode(&read),
        Ok(String::from(
            r#"{"tool":"read","arguments":{"file":"file_7"}}"#
        ))
    );
    assert_eq!(
        codec.decode(r#"{"tool":"read","arguments":{"file":"file_7"}}"#),
        Ok(read.clone())
    );

    let CompiledActionSurface::HybridTypedShell { typed_shell, .. } =
        hybrid.surface().action_surface()
    else {
        panic!("the hybrid profile should compile its typed shell codec")
    };
    assert_eq!(
        typed_shell.encode(&read),
        Ok(String::from("cat src/retry.rs"))
    );
    assert_eq!(typed_shell.decode("cat src/retry.rs"), Ok(read));
    assert_eq!(
        typed_shell.encode(&tests),
        Ok(String::from("pytest tests/retry.rs::retry_passes"))
    );
    assert_eq!(
        typed_shell.decode("pytest tests/retry.rs::retry_passes"),
        Ok(tests)
    );
}

#[test]
fn testing_compiler_reports_a_typed_profile_surface_compilation_error() {
    let (mut contract, file, _quoted_source, _retry_test, _quoted_test) = typed_shell_contract();
    contract.readable_file_labels.remove(&file);
    let profile = profile("generic-shell", ActionSurfaceProfile::HybridTypedShell);
    let mut compiler = TestingConstraintCompiler::new();

    let contract = effective_contract(&contract, ActionSpaceRefinement::default());
    assert_eq!(
        compiler.compile(&profile, &contract),
        Err(CompilerError::Surface {
            error: ModelSurfaceError::TypedShell {
                error: TypedShellError::MissingFileLabel { file },
            },
        })
    );
    assert!(compiler.history().is_empty());
}

#[test]
fn dot_txt_compiler_reports_unsupported_integration_without_prompt_emulation() {
    let file = FileRef::new(FileId::new(7));
    let contract = contract(file, true);
    let profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let mut compiler = DotTxtConstraintCompiler::new();

    let contract = effective_contract(&contract, ActionSpaceRefinement::default());
    let error = compiler
        .compile(&profile, &contract)
        .expect_err("the real .txt compiler integration is intentionally unavailable");

    assert_eq!(
        error,
        CompilerError::Unsupported {
            integration: ".txt constraint compiler",
        }
    );
}

#[test]
fn scripted_model_returns_one_queued_typed_action_per_synchronous_call() {
    let file = FileRef::new(FileId::new(7));
    let first = Action::Read(Read::new(file));
    let second = Action::Search(Search::new("retry"));
    let finish = Action::Finish(Finish::new(
        FinishStatus::NoChangeRequired,
        "No change is needed.",
    ));
    let mut compiler = TestingConstraintCompiler::new();
    let profile = profile("generic-tools", ActionSurfaceProfile::StructuredJson);
    let constraint = compile(&mut compiler, &profile, &contract(file, true));
    let first_context = project_context(
        "Read retry code",
        &KnowledgeState::default(),
        &[],
        &ContextConfig::default(),
    );
    let second_context = project_context(
        "Search retry code",
        &KnowledgeState::default(),
        &[],
        &ContextConfig::default(),
    );
    let finish_context = project_context(
        "Finish",
        &KnowledgeState::default(),
        &[],
        &ContextConfig::default(),
    );
    let mut model = ScriptedModel::new(vec![first.clone(), second.clone(), finish.clone()]);

    assert_eq!(
        generate(&mut model, &first_context, &constraint),
        Ok(ModelGeneration::Canonical(first))
    );
    assert_eq!(
        generate(&mut model, &second_context, &constraint),
        Ok(ModelGeneration::Canonical(second))
    );
    assert_eq!(
        generate(&mut model, &finish_context, &constraint),
        Ok(ModelGeneration::Canonical(finish))
    );
    assert_eq!(
        model.contexts(),
        &[
            first_context.clone(),
            second_context.clone(),
            finish_context.clone(),
        ]
    );

    assert_eq!(
        generate(&mut model, &finish_context, &constraint),
        Err(ModelError::ScriptExhausted)
    );
    assert_eq!(
        model.contexts(),
        &[
            first_context,
            second_context,
            finish_context.clone(),
            finish_context,
        ]
    );
}

#[test]
fn structured_json_codec_round_trips_every_action_with_canonical_tagged_json() {
    let (contract, file, test, revision) = structured_json_contract();
    let codec = structured_codec(&contract);
    let cases = [
        (
            Action::Read(Read::new(file)),
            r#"{"tool":"read","arguments":{"file":"file_7"}}"#,
        ),
        (
            Action::Search(Search::new("retry")),
            r#"{"tool":"search","arguments":{"query":"retry"}}"#,
        ),
        (
            Action::Edit(Edit::new(file, revision, "false", "true")),
            r#"{"tool":"edit","arguments":{"file":"file_7","base_revision":"rev_42","search":"false","replacement":"true"}}"#,
        ),
        (
            Action::RunTests(RunTests::new(vec![test])),
            r#"{"tool":"run_tests","arguments":{"tests":["test_3"]}}"#,
        ),
        (
            Action::Finish(Finish::new(FinishStatus::Fixed, "Retry is fixed.")),
            r#"{"tool":"finish","arguments":{"status":"fixed","summary":"Retry is fixed."}}"#,
        ),
    ];

    for (action, json) in cases {
        assert_eq!(codec.encode(&action), Ok(String::from(json)));
        assert_eq!(codec.decode(json), Ok(action));
    }
}

#[test]
fn structured_json_codec_rejects_malformed_and_noncanonical_documents() {
    let (contract, _file, _test, _revision) = structured_json_contract();
    let codec = structured_codec(&contract);

    for json in [
        "{",
        "[]",
        r#"{"tool":"read","arguments":{"file":"file_7"}} trailing"#,
        r#"{"tool":"read","arguments":{"file":"file_7"}}{"tool":"search","arguments":{"query":"retry"}}"#,
    ] {
        assert!(matches!(
            codec.decode(json),
            Err(StructuredJsonError::MalformedJson { .. })
        ));
    }

    for json in [
        r#"{ "tool":"read","arguments":{"file":"file_7"}}"#,
        r#"{"arguments":{"file":"file_7"},"tool":"read"}"#,
        r#"{"tool":"read","arguments":{"file":"file_7","ignored":true}}"#,
        r#"{"tool":"read","arguments":{"file":"file_7"},"ignored":true}"#,
    ] {
        assert_eq!(
            codec.decode(json),
            Err(StructuredJsonError::NonCanonicalJson)
        );
    }
}

#[test]
fn structured_json_codec_defensively_enforces_the_exact_turn_contract() {
    let (contract, file, test, revision) = structured_json_contract();
    let codec = structured_codec(&contract);
    let violations = [
        Action::Read(Read::new(FileRef::new(FileId::new(99)))),
        Action::Search(Search::new("")),
        Action::Edit(Edit::new(file, Revision::new("stale"), "false", "true")),
        Action::RunTests(RunTests::new(Vec::new())),
        Action::RunTests(RunTests::new(vec![TestRef::new(TestId::new(99))])),
    ];

    for action in violations {
        let json = serde_json::to_string(&action).expect("typed actions should serialize");
        assert_eq!(
            codec.decode(&json),
            Err(StructuredJsonError::ContractViolation { action })
        );
    }

    let allowed_edit = Action::Edit(Edit::new(file, revision, "false", "true"));
    assert!(codec.encode(&allowed_edit).is_ok());
    assert!(
        codec
            .encode(&Action::RunTests(RunTests::new(vec![test])))
            .is_ok()
    );

    let mut no_fixed_finish = contract;
    no_fixed_finish
        .finish_statuses
        .retain(|status| *status != FinishStatus::Fixed);
    let codec = structured_codec(&no_fixed_finish);
    let finish = Action::Finish(Finish::new(FinishStatus::Fixed, "Unsupported evidence."));
    assert_eq!(
        codec.encode(&finish),
        Err(StructuredJsonError::ContractViolation { action: finish })
    );
}

#[test]
fn structured_json_codec_keeps_the_exact_contract_snapshot_used_for_its_turn() {
    let (mut old_contract, old_file, _test, _revision) = structured_json_contract();
    let codec = structured_codec(&old_contract);
    let new_file = FileRef::new(FileId::new(99));
    old_contract.readable_files = vec![new_file];

    assert_eq!(
        codec.decode(r#"{"tool":"read","arguments":{"file":"file_7"}}"#),
        Ok(Action::Read(Read::new(old_file)))
    );
    assert_eq!(
        codec.decode(r#"{"tool":"read","arguments":{"file":"file_99"}}"#),
        Err(StructuredJsonError::ContractViolation {
            action: Action::Read(Read::new(new_file)),
        })
    );
}

#[test]
fn typed_shell_codec_round_trips_supported_actions_with_canonical_words() {
    let (contract, source, quoted_source, retry_test, quoted_test) = typed_shell_contract();
    let codec = typed_shell_codec(&contract)
        .expect("the complete unambiguous contract should define a codec");
    let cases = [
        (
            Action::Read(Read::new(source)),
            String::from("cat src/retry.rs"),
        ),
        (
            Action::Read(Read::new(quoted_source)),
            String::from("cat 'src/owner'\\''s retry.rs'"),
        ),
        (
            Action::Search(Search::new("don't retry twice")),
            String::from("rg 'don'\\''t retry twice'"),
        ),
        (
            Action::RunTests(RunTests::new(vec![retry_test, quoted_test])),
            String::from(
                "pytest tests/retry.rs::retry_passes 'tests/owner'\\''s retry.rs::case[param value]'",
            ),
        ),
    ];

    for (action, command) in cases {
        assert_eq!(codec.encode(&action), Ok(command.clone()));
        assert_eq!(codec.decode(&command), Ok(action));
    }

    let literal_metacharacters = "rg 'retry; $(pwd) > output # literal'";
    assert_eq!(
        codec.decode(literal_metacharacters),
        Ok(Action::Search(Search::new(
            "retry; $(pwd) > output # literal"
        )))
    );
}

#[test]
fn typed_shell_codec_rejects_noncanonical_or_unsupported_commands() {
    let (contract, _source, _quoted_source, _retry_test, _quoted_test) = typed_shell_contract();
    let codec = typed_shell_codec(&contract)
        .expect("the complete unambiguous contract should define a codec");

    for command in [
        "cat src/retry.rs; pytest tests/retry.rs::retry_passes",
        "cat src/retry.rs > output",
        "cat $(pwd)",
        "cat `pwd`",
        "cat src/retry.rs # comment",
        " cat src/retry.rs",
        "cat  src/retry.rs",
        "cat src/retry.rs ",
        "cat 'src/retry.rs'",
    ] {
        assert_eq!(
            codec.decode(command),
            Err(TypedShellError::NonCanonicalSyntax)
        );
    }

    assert_eq!(
        codec.decode("cat 'unterminated"),
        Err(TypedShellError::MalformedSyntax)
    );
    assert_eq!(
        codec.decode("ls src/retry.rs"),
        Err(TypedShellError::UnsupportedCommand {
            command: String::from("ls"),
        })
    );
}

#[test]
fn typed_shell_codec_reports_arity_unknown_labels_and_contract_violations() {
    let (mut contract, source, _quoted_source, _retry_test, _quoted_test) = typed_shell_contract();
    let codec = typed_shell_codec(&contract)
        .expect("the complete unambiguous contract should define a codec");

    assert_eq!(
        codec.decode("cat"),
        Err(TypedShellError::WrongArity { command: "cat" })
    );
    assert_eq!(
        codec.decode("cat src/retry.rs extra"),
        Err(TypedShellError::WrongArity { command: "cat" })
    );
    assert_eq!(
        codec.decode("pytest"),
        Err(TypedShellError::WrongArity { command: "pytest" })
    );
    assert_eq!(
        codec.decode("cat src/missing.rs"),
        Err(TypedShellError::UnknownFileLabel {
            label: String::from("src/missing.rs"),
        })
    );
    assert_eq!(
        codec.decode("pytest tests/missing.rs::case"),
        Err(TypedShellError::UnknownTestLabel {
            label: String::from("tests/missing.rs::case"),
        })
    );
    assert_eq!(
        codec.decode("rg ''"),
        Err(TypedShellError::ContractViolation {
            action: Action::Search(Search::new("")),
        })
    );

    contract.can_search = false;
    let codec =
        typed_shell_codec(&contract).expect("search policy does not affect label resolution");
    assert_eq!(
        codec.decode("rg retry"),
        Err(TypedShellError::ContractViolation {
            action: Action::Search(Search::new("retry")),
        })
    );
    assert_eq!(
        codec.encode(&Action::Edit(Edit::new(
            source,
            Revision::new("1"),
            "old",
            "new",
        ))),
        Err(TypedShellError::StructuredActionRequired { action: "edit" })
    );
    assert_eq!(
        codec.encode(&Action::Finish(Finish::new(
            FinishStatus::Blocked,
            "Need input",
        ))),
        Err(TypedShellError::StructuredActionRequired { action: "finish" })
    );
}

#[test]
fn typed_shell_codec_rejects_missing_and_ambiguous_contract_labels() {
    let (mut contract, source, _quoted_source, _retry_test, _quoted_test) = typed_shell_contract();
    contract.readable_file_labels.remove(&source);
    assert_eq!(
        typed_shell_codec(&contract),
        Err(TypedShellError::MissingFileLabel { file: source })
    );

    let (mut contract, _source, quoted_source, _retry_test, _quoted_test) = typed_shell_contract();
    contract
        .readable_file_labels
        .insert(quoted_source, RelativePath::new("src/retry.rs"));
    assert_eq!(
        typed_shell_codec(&contract),
        Err(TypedShellError::AmbiguousFileLabel {
            label: String::from("src/retry.rs"),
        })
    );

    let (mut contract, _source, _quoted_source, retry_test, _quoted_test) = typed_shell_contract();
    contract.runnable_test_labels.remove(&retry_test);
    assert_eq!(
        typed_shell_codec(&contract),
        Err(TypedShellError::MissingTestLabel { test: retry_test })
    );

    let (mut contract, _source, _quoted_source, _retry_test, quoted_test) = typed_shell_contract();
    contract
        .runnable_test_labels
        .insert(quoted_test, String::from("tests/retry.rs::retry_passes"));
    assert_eq!(
        typed_shell_codec(&contract),
        Err(TypedShellError::AmbiguousTestLabel {
            label: String::from("tests/retry.rs::retry_passes"),
        })
    );
}

#[test]
fn typed_shell_codec_keeps_the_exact_contract_snapshot_used_for_its_turn() {
    let (mut old_contract, old_file, _quoted_source, _retry_test, _quoted_test) =
        typed_shell_contract();
    let codec = typed_shell_codec(&old_contract)
        .expect("the old contract should define an owned turn codec");
    let new_file = FileRef::new(FileId::new(99));
    old_contract.readable_files = vec![new_file];
    old_contract.readable_file_labels =
        BTreeMap::from([(new_file, RelativePath::new("src/retry.rs"))]);

    assert_eq!(
        codec.decode("cat src/retry.rs"),
        Ok(Action::Read(Read::new(old_file)))
    );
}
