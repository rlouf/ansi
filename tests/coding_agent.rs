use std::collections::VecDeque;
use std::num::NonZeroUsize;

use ansi::effect::{EffectEvent, EffectOutcome, EffectTarget, RetryPolicy};
use ansi::provider::conversation::{
    AssistantMessage, ConversationCursor, ConversationMessage, ToolCall,
};
use ansi::provider::model::{
    CancellationToken, ConversationModel, ConversationModelOutput, ModelError, ModelEventSink,
    ModelGeneration, ProviderRequest,
};
use ansi::runtime::agent::{
    AgentState, CodingAgent, CodingAgentError, CodingAgentEvent, CodingAgentEventSink,
    CodingStepOutcome, CodingTraceEvent, RecoveryConfig,
};
use ansi::runtime::session::SessionEvent;
use ansi::runtime::turn::TurnInvocation;
use ansi::semantic::action::Action;
use ansi::semantic::observation::Observation;
use ansi::surface::builtin::CLAUDE_TOOL_NAMES;
use ansi::surface::profile::{ModelProfile, pi};
use ansi::world::filesystem::FilesystemWorld;
use ansi::{SchemaConstraintMode, StaticSchemaCompiler};
use serde_json::json;
use tempfile::TempDir;

#[derive(Debug, Clone)]
struct RequestRecord {
    cursor: ConversationCursor,
    tool_names: Vec<String>,
    system_prompt: String,
    last_result_is_error: Option<bool>,
}

#[derive(Debug)]
struct ScriptedConversationModel {
    outputs: VecDeque<Result<ConversationModelOutput, ModelError>>,
    requests: Vec<RequestRecord>,
}

struct RejectStartedEffect;

impl CodingAgentEventSink for RejectStartedEffect {
    fn emit(&mut self, _event: CodingAgentEvent) {}

    fn checkpoint(&mut self, event: &SessionEvent) -> Result<(), String> {
        if let SessionEvent::EffectRecorded(EffectEvent::Started { id }) = event {
            let _ = id;
            return Err("checkpoint unavailable".to_owned());
        }
        Ok(())
    }
}

impl ScriptedConversationModel {
    fn new(outputs: Vec<Result<ConversationModelOutput, ModelError>>) -> Self {
        Self {
            outputs: outputs.into(),
            requests: Vec::new(),
        }
    }
}

impl ConversationModel for ScriptedConversationModel {
    fn generate<'a>(
        &'a mut self,
        request: &'a ProviderRequest,
        _events: &'a mut dyn ModelEventSink,
        _cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async move {
            self.requests.push(RequestRecord {
                cursor: request.conversation().cursor(),
                tool_names: request
                    .tools()
                    .iter()
                    .map(|definition| definition.name().to_owned())
                    .collect(),
                system_prompt: request.system_prompt().to_owned(),
                last_result_is_error: request.conversation().messages().last().and_then(
                    |message| match message {
                        ConversationMessage::ToolResult(result) => Some(result.is_error()),
                        ConversationMessage::User(_) | ConversationMessage::Assistant(_) => None,
                    },
                ),
            });
            self.outputs.pop_front().unwrap_or_else(|| {
                Err(ModelError::InvalidResponse {
                    message: "script exhausted".to_owned(),
                })
            })
        })
    }
}

fn output(message: AssistantMessage) -> Result<ConversationModelOutput, ModelError> {
    Ok(ConversationModelOutput {
        message,
        usage: None,
        timing: None,
    })
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall::new(id, name, serde_json::to_string(&arguments).unwrap())
}

fn agent(
    workspace: &TempDir,
    outputs: Vec<Result<ConversationModelOutput, ModelError>>,
) -> CodingAgent<ScriptedConversationModel> {
    CodingAgent::with_profile(
        ScriptedConversationModel::new(outputs),
        FilesystemWorld::new(workspace.path()).unwrap(),
        "Fix the workspace.",
        ModelProfile::claude_code(),
    )
    .unwrap()
}

#[test]
fn terminal_response_accepts_a_follow_up_in_the_same_conversation() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![
            output(AssistantMessage::text("First answer.")),
            output(AssistantMessage::text("Second answer.")),
        ],
    );

    assert_eq!(agent.state(), AgentState::Running);
    assert_eq!(
        agent.submit_user("too early"),
        Err(CodingAgentError::InvalidState {
            expected: AgentState::AwaitingUser,
            actual: AgentState::Running,
        })
    );
    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Finished { message_index: 1 }
    );
    assert_eq!(agent.state(), AgentState::AwaitingUser);

    agent.submit_user("Follow up.").unwrap();
    assert_eq!(agent.state(), AgentState::Running);
    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Finished { message_index: 3 }
    );
    assert_eq!(agent.state(), AgentState::AwaitingUser);
    assert_eq!(agent.conversation().messages().len(), 4);
}

#[test]
fn context_compaction_preserves_history_and_changes_only_model_input() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![
            output(AssistantMessage::text("First answer.")),
            output(AssistantMessage::text("Second answer.")),
        ],
    );

    agent.step().unwrap();
    let canonical = agent.conversation().clone();
    agent
        .compact_context(
            "Earlier: the first answer was accepted.",
            "test-summary",
            "v1",
        )
        .unwrap();

    assert_eq!(agent.conversation(), &canonical);
    assert_eq!(agent.model_conversation().messages().len(), 1);
    assert_eq!(agent.context_transforms().len(), 1);
    assert_eq!(agent.context_transforms()[0].source(), &canonical);

    agent.submit_user("Continue.").unwrap();
    agent.step().unwrap();
    let request = &agent.model_invocations()[1].request;
    assert_eq!(request.conversation().messages().len(), 2);
    let ConversationMessage::User(summary) = &request.conversation().messages()[0] else {
        panic!("compacted request should start with the summary");
    };
    assert_eq!(summary.content(), "Earlier: the first answer was accepted.");
    assert_eq!(agent.conversation().messages().len(), 4);

    let mut replayed = crate::agent(&workspace, Vec::new());
    replayed
        .apply_session_events(agent.session_events())
        .unwrap();
    assert_eq!(replayed.conversation(), agent.conversation());
    assert_eq!(replayed.model_conversation(), agent.model_conversation());
    assert_eq!(replayed.context_transforms(), agent.context_transforms());
}

fn known_file(
    agent: &CodingAgent<ScriptedConversationModel>,
    path: &str,
) -> ansi::semantic::refs::FileRef {
    agent
        .knowledge()
        .files()
        .values()
        .find(|file| file.path() == std::path::Path::new(path))
        .map(|file| file.reference())
        .unwrap()
}

#[test]
fn typed_read_observation_unlocks_edit_and_ambient_change_revokes_it() {
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("input.txt");
    std::fs::write(&path, "first\n").unwrap();
    let mut agent = agent(
        &workspace,
        vec![
            output(AssistantMessage::new(
                "",
                vec![call("read_1", "Read", json!({"file_path": "input.txt"}))],
            )),
            output(AssistantMessage::text("Done.")),
        ],
    );

    assert!(matches!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue { .. }
    ));
    let file = known_file(&agent, "input.txt");
    let old_revision = agent.knowledge().current_revision(file).unwrap().clone();
    assert_eq!(
        agent
            .knowledge()
            .snapshot(file, &old_revision)
            .unwrap()
            .contents(),
        "first\n"
    );
    assert!(agent.action_domain().editable_files().contains_key(&file));

    std::fs::write(&path, "external\n").unwrap();
    assert!(matches!(
        agent.step().unwrap(),
        CodingStepOutcome::Finished { .. }
    ));
    assert_ne!(
        agent.knowledge().current_revision(file),
        Some(&old_revision)
    );
    assert!(agent.knowledge().snapshot(file, &old_revision).is_some());
    assert!(agent.knowledge().fresh_snapshot(file).is_none());
}

#[test]
fn bash_observation_rescans_files_created_during_the_call() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![output(AssistantMessage::new(
            "",
            vec![call(
                "bash_1",
                "Bash",
                json!({"command": "printf created > made.txt"}),
            )],
        ))],
    );

    assert!(matches!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue {
            tool_results: 1,
            tool_errors: 0
        }
    ));
    let file = known_file(&agent, "made.txt");
    assert!(agent.knowledge().current_revision(file).is_some());
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("made.txt")).unwrap(),
        "created"
    );
    let turn = &agent.trajectory().turns()[0];
    assert!(matches!(turn.actions.as_slice(), [Action::Bash(_)]));
    assert!(
        turn.observations
            .iter()
            .any(|observation| matches!(observation, Observation::CommandFinished(_)))
    );
    assert!(matches!(
        turn.observations.last(),
        Some(Observation::WorkspaceObserved(_))
    ));
    let [planned, started, completed] = agent.effect_events() else {
        panic!("bash should record one complete effect lifecycle");
    };
    let EffectEvent::Planned {
        id,
        target: EffectTarget::Action(Action::Bash(_)),
        retry_policy: RetryPolicy::Unsafe,
    } = planned
    else {
        panic!("bash should be planned as unsafe to retry");
    };
    let EffectEvent::Started { id: started_id } = started else {
        panic!("bash should record its start");
    };
    let EffectEvent::Completed {
        id: completed_id,
        outcome: EffectOutcome::Observations(observations),
    } = completed
    else {
        panic!("bash should record its observations");
    };
    assert_eq!(id, started_id);
    assert_eq!(id, completed_id);
    assert_eq!(observations.len(), 2);

    let mut interrupted = Vec::new();
    for event in agent.session_events() {
        match event {
            ansi::runtime::session::SessionEvent::EffectRecorded(EffectEvent::Planned {
                id,
                target,
                retry_policy,
            }) => {
                let _ = (id, target, retry_policy);
                interrupted.push(event.clone());
            }
            ansi::runtime::session::SessionEvent::EffectRecorded(EffectEvent::Started { id }) => {
                let _ = id;
                interrupted.push(event.clone());
            }
            ansi::runtime::session::SessionEvent::EffectRecorded(terminal) => {
                let _ = terminal;
            }
            ansi::runtime::session::SessionEvent::ModelInvocationPrepared(invocation) => {
                let _ = invocation;
            }
            ansi::runtime::session::SessionEvent::ModelInvocationFailed(failure) => {
                let _ = failure;
            }
            ansi::runtime::session::SessionEvent::ContextTransformed(transform) => {
                let _ = transform;
            }
            ansi::runtime::session::SessionEvent::MessageAppended(message) => {
                let _ = message;
            }
            ansi::runtime::session::SessionEvent::KnowledgeObserved(observation) => {
                let _ = observation;
            }
            ansi::runtime::session::SessionEvent::TraceAppended(trace) => {
                let _ = trace;
            }
            ansi::runtime::session::SessionEvent::TurnRecorded(turn) => {
                let _ = turn;
            }
            ansi::runtime::session::SessionEvent::UserActionRecorded(action) => {
                let _ = action;
            }
            ansi::runtime::session::SessionEvent::SkillCatalogObserved(catalog) => {
                let _ = catalog;
            }
            ansi::runtime::session::SessionEvent::SkillActivated(activation) => {
                let _ = activation;
            }
            ansi::runtime::session::SessionEvent::SkillResourceRead(resource) => {
                let _ = resource;
            }
            ansi::runtime::session::SessionEvent::TurnStarted(turn) => {
                let _ = turn;
            }
            ansi::runtime::session::SessionEvent::StateChanged(state) => {
                let _ = state;
            }
        }
    }
    let mut recovered = crate::agent(&workspace, Vec::new());
    recovered.apply_session_events(&interrupted).unwrap();
    recovered.recover_interrupted_effects();
    let Some(EffectEvent::Ambiguous { id: ambiguous }) = recovered.effect_events().last() else {
        panic!("interrupted effect should become ambiguous");
    };
    assert_eq!(ambiguous, id);
}

#[test]
fn mutating_action_does_not_start_without_a_durable_started_checkpoint() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![output(AssistantMessage::new(
            "",
            vec![call(
                "bash_1",
                "Bash",
                json!({"command": "printf forbidden > should-not-exist.txt"}),
            )],
        ))],
    );
    let outcome = agent
        .step_with_events(&mut RejectStartedEffect)
        .expect("checkpoint failure should become a model-visible tool error");

    assert_eq!(
        outcome,
        CodingStepOutcome::Continue {
            tool_results: 1,
            tool_errors: 1,
        }
    );
    assert!(!workspace.path().join("should-not-exist.txt").exists());
    let [
        EffectEvent::Planned {
            id: planned,
            target: _target,
            retry_policy: _retry_policy,
        },
        EffectEvent::Started { id: started },
    ] = agent.effect_events()
    else {
        panic!("only planned and started facts should exist");
    };
    assert_eq!(planned, started);
}

#[test]
fn tool_failures_are_correlated_results_and_the_next_turn_recovers() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("input.txt"), "hello\n").unwrap();
    let first = AssistantMessage::new(
        "I'll inspect it.",
        vec![
            call("read_1", "Read", json!({"file_path": "input.txt"})),
            call("bad_1", "Unknown", json!({"summary": "too early"})),
        ],
    );
    let mut agent = agent(
        &workspace,
        vec![output(first), output(AssistantMessage::text("Done."))],
    );

    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue {
            tool_results: 2,
            tool_errors: 1,
        }
    );
    assert_eq!(agent.conversation().messages().len(), 4);
    let ConversationMessage::ToolResult(success) = &agent.conversation().messages()[2] else {
        panic!("the first call should have a result")
    };
    assert_eq!(success.tool_call_id(), "read_1");
    assert!(!success.is_error());
    let ConversationMessage::ToolResult(error) = &agent.conversation().messages()[3] else {
        panic!("the unsupported call should have a result")
    };
    assert_eq!(error.tool_call_id(), "bad_1");
    assert!(error.is_error());
    assert!(error.content().contains("unknown_tool"));

    let finished = agent.step().unwrap();
    let CodingStepOutcome::Finished { message_index } = finished else {
        panic!("text without calls should complete the task")
    };
    assert_eq!(agent.assistant_text(message_index), Some("Done."));
    assert_eq!(agent.model().requests.len(), 2);
    assert_eq!(agent.profile().identity().as_str(), "claude-code");
    assert_eq!(
        agent.model().requests[0].tool_names,
        CLAUDE_TOOL_NAMES.map(String::from)
    );
    assert_eq!(agent.model().requests[1].last_result_is_error, Some(true));
    assert!(
        agent.model().requests[0]
            .system_prompt
            .contains("expert coding assistant")
    );
    assert!(
        agent.model().requests[0]
            .system_prompt
            .contains("Run tests and other checks through Bash")
    );
}

#[test]
fn new_agent_uses_the_pi_profile_by_default() {
    let workspace = TempDir::new().unwrap();
    let mut agent = CodingAgent::new(
        ScriptedConversationModel::new(vec![output(AssistantMessage::text("Done."))]),
        FilesystemWorld::new(workspace.path()).unwrap(),
        "Inspect the workspace.",
    )
    .unwrap();

    assert!(matches!(
        agent.step().unwrap(),
        CodingStepOutcome::Finished { .. }
    ));
    assert_eq!(agent.profile().identity().as_str(), "pi");
    assert_eq!(
        agent.model().requests[0].tool_names,
        ["read", "bash", "edit", "write"].map(String::from)
    );
    assert_eq!(
        agent.trajectory().turns()[0].schema_mode,
        SchemaConstraintMode::Baseline
    );
}

#[test]
fn compiler_receives_and_records_the_exact_turn_surface() {
    let workspace = TempDir::new().unwrap();
    let mut agent = CodingAgent::new(
        ScriptedConversationModel::new(vec![output(AssistantMessage::text("Done."))]),
        FilesystemWorld::new(workspace.path()).unwrap(),
        "Inspect the workspace.",
    )
    .unwrap()
    .with_compiler(StaticSchemaCompiler::new());

    agent.step().unwrap();

    let turn = &agent.trajectory().turns()[0];
    assert_eq!(turn.schema_mode, SchemaConstraintMode::Static);
    assert_eq!(turn.action_domain, agent.action_domain());
    assert_eq!(turn.surface, agent.tool_definitions());
    let invocation = TurnInvocation::new(agent.model_invocations()[0].clone());
    let encoded = serde_json::to_vec(&invocation).unwrap();
    let decoded: TurnInvocation = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded, invocation);
}

#[test]
fn user_defined_profile_enforces_its_tool_allowlist() {
    let workspace = TempDir::new().unwrap();
    let profile =
        ModelProfile::new("read-only", "Inspect files without modifying them.").bind(pi::read());
    let mut agent = CodingAgent::with_profile(
        ScriptedConversationModel::new(vec![output(AssistantMessage::new(
            "",
            vec![call(
                "write_1",
                "write",
                json!({"path": "created.txt", "content": "no"}),
            )],
        ))]),
        FilesystemWorld::new(workspace.path()).unwrap(),
        "Inspect the workspace.",
        profile,
    )
    .unwrap();

    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue {
            tool_results: 1,
            tool_errors: 1,
        }
    );
    assert!(!workspace.path().join("created.txt").exists());
    let ConversationMessage::ToolResult(result) = &agent.conversation().messages()[2] else {
        panic!("the rejected call should receive a correlated result")
    };
    assert_eq!(result.tool_name(), "write");
    assert!(
        result
            .content()
            .contains("profile read-only does not expose it")
    );
}

#[test]
fn shell_command_profile_lowers_command_text_and_continues_the_conversation() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("input.txt"), "alpha\nbeta\n").unwrap();
    let model = ScriptedConversationModel::new(vec![
        output(AssistantMessage::text("cat input.txt")),
        output(AssistantMessage::text("Inspected.")),
    ]);
    let mut agent = CodingAgent::with_profile(
        model,
        FilesystemWorld::new(workspace.path()).unwrap(),
        "Inspect input.txt.",
        ModelProfile::shell_command(),
    )
    .unwrap();

    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue {
            tool_results: 1,
            tool_errors: 0,
        }
    );
    let ConversationMessage::Assistant(command) = &agent.conversation().messages()[1] else {
        panic!("shell command text should remain an assistant message")
    };
    assert_eq!(command.content(), "cat input.txt");
    assert_eq!(command.tool_calls()[0].name(), "shell_command");
    let ConversationMessage::ToolResult(result) = &agent.conversation().messages()[2] else {
        panic!("shell command should receive a correlated result")
    };
    assert!(result.content().contains("alpha"));
    assert_eq!(
        agent.model().requests[0].tool_names,
        ["Edit", "Write", "Bash"].map(String::from)
    );
    assert!(matches!(
        agent.step().unwrap(),
        CodingStepOutcome::Finished { .. }
    ));
}

#[test]
fn malformed_shell_command_is_a_recoverable_tool_error() {
    let workspace = TempDir::new().unwrap();
    let mut agent = CodingAgent::with_profile(
        ScriptedConversationModel::new(vec![output(AssistantMessage::text("cat"))]),
        FilesystemWorld::new(workspace.path()).unwrap(),
        "Inspect a file.",
        ModelProfile::shell_command(),
    )
    .unwrap();

    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue {
            tool_results: 1,
            tool_errors: 1,
        }
    );
    let ConversationMessage::ToolResult(result) = &agent.conversation().messages()[2] else {
        panic!("invalid shell command should receive an error result")
    };
    assert!(result.content().contains("wrong number of arguments"));
}

#[test]
fn shell_command_profile_rejects_unexposed_structured_calls() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("input.txt"), "secret\n").unwrap();
    let mut agent = CodingAgent::with_profile(
        ScriptedConversationModel::new(vec![output(AssistantMessage::new(
            "",
            vec![call(
                "guessed_read",
                "Read",
                json!({"file_path": "input.txt"}),
            )],
        ))]),
        FilesystemWorld::new(workspace.path()).unwrap(),
        "Inspect a file.",
        ModelProfile::shell_command(),
    )
    .unwrap();

    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue {
            tool_results: 1,
            tool_errors: 1,
        }
    );
    let ConversationMessage::ToolResult(result) = &agent.conversation().messages()[2] else {
        panic!("unexposed call should receive an error result")
    };
    assert!(result.content().contains("unknown_tool"));
    assert!(result.content().contains("does not expose it"));
    assert!(!result.content().contains("secret"));
}

#[test]
fn transient_model_failures_retry_the_exact_unchanged_prefix() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![
            Err(ModelError::Transport {
                message: String::from("connection reset"),
            }),
            Err(ModelError::InvalidResponse {
                message: String::from("truncated tool call"),
            }),
            output(AssistantMessage::text("Recovered.")),
        ],
    );

    let outcome = agent.step().unwrap();

    assert!(matches!(outcome, CodingStepOutcome::Finished { .. }));
    assert_eq!(agent.model().requests.len(), 3);
    assert_eq!(
        agent.model().requests[0].cursor,
        agent.model().requests[1].cursor
    );
    assert_eq!(
        agent.model().requests[1].cursor,
        agent.model().requests[2].cursor
    );
    assert_eq!(agent.conversation().messages().len(), 2);
    assert!(matches!(
        &agent.trace()[0],
        CodingTraceEvent::ModelAttemptFailed {
            attempt: 1,
            retryable: true,
            ..
        }
    ));
    assert!(matches!(
        &agent.trace()[1],
        CodingTraceEvent::ModelAttemptFailed {
            attempt: 2,
            retryable: true,
            ..
        }
    ));
}

#[test]
fn permanent_model_failures_stop_without_mutating_the_conversation() {
    let workspace = TempDir::new().unwrap();
    let failure = ModelError::HttpStatus {
        status: 401,
        request_id: Some(String::from("request_unauthorized")),
        message: String::from("unauthorized"),
    };
    let mut agent = agent(&workspace, vec![Err(failure.clone())]);
    let initial = agent.conversation().cursor();

    assert_eq!(agent.step(), Err(CodingAgentError::Model(failure)));
    assert_eq!(agent.conversation().cursor(), initial);
    assert_eq!(agent.model().requests.len(), 1);
    assert!(matches!(
        &agent.trace()[0],
        CodingTraceEvent::ModelAttemptFailed {
            retryable: false,
            ..
        }
    ));
}

#[test]
fn transient_model_retries_are_bounded_and_typed() {
    let workspace = TempDir::new().unwrap();
    let failure = || ModelError::Transport {
        message: String::from("offline"),
    };
    let mut agent = agent(
        &workspace,
        vec![Err(failure()), Err(failure()), Err(failure())],
    );

    let error = agent.step().unwrap_err();

    assert_eq!(
        error,
        CodingAgentError::ModelRetriesExhausted {
            attempts: 3,
            last_error: failure(),
        }
    );
    assert_eq!(agent.model().requests.len(), 3);
    assert_eq!(agent.conversation().messages().len(), 1);
}

#[test]
fn trace_uses_cursors_and_indexes_without_copying_message_payloads() {
    const SENTINEL: &str = "UNIQUE_LARGE_TOOL_PAYLOAD_7d50af9b";
    let workspace = TempDir::new().unwrap();
    std::fs::write(
        workspace.path().join("payload.txt"),
        format!("prefix\n{SENTINEL}\nsuffix\n"),
    )
    .unwrap();
    let mut agent = agent(
        &workspace,
        vec![
            output(AssistantMessage::new(
                "",
                vec![call(
                    "read_payload",
                    "Read",
                    json!({"file_path": "payload.txt"}),
                )],
            )),
            output(AssistantMessage::text("Inspected.")),
        ],
    );

    assert!(matches!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue { .. }
    ));
    let conversation_json = serde_json::to_string(agent.conversation()).unwrap();
    let trace_json = serde_json::to_string(agent.trace()).unwrap();
    assert_eq!(conversation_json.matches(SENTINEL).count(), 1);
    assert!(!trace_json.contains(SENTINEL));
    let first_cursor = &agent.model().requests[0].cursor;
    assert_eq!(first_cursor.message_count(), 1);
    assert!(matches!(
        &agent.trace()[0],
        CodingTraceEvent::AssistantAppended { before, after, .. }
            if before.message_count() == 1
                && after.message_count() == 2
                && before.chain_digest() != after.chain_digest()
    ));

    assert!(matches!(
        agent.step().unwrap(),
        CodingStepOutcome::Finished { .. }
    ));
}

#[test]
fn excess_calls_receive_results_but_do_not_execute() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("a.txt"), "a\n").unwrap();
    std::fs::write(workspace.path().join("b.txt"), "b\n").unwrap();
    let first = AssistantMessage::new(
        "",
        vec![
            call("a", "Read", json!({"file_path": "a.txt"})),
            call("b", "Read", json!({"file_path": "b.txt"})),
        ],
    );
    let mut agent = agent(&workspace, vec![output(first)])
        .with_recovery_config(RecoveryConfig::new(NonZeroUsize::MIN, NonZeroUsize::MIN));

    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Continue {
            tool_results: 2,
            tool_errors: 1,
        }
    );
    let ConversationMessage::ToolResult(second) = &agent.conversation().messages()[3] else {
        panic!("the second call should receive a bounded error result")
    };
    assert_eq!(second.tool_call_id(), "b");
    assert!(second.content().contains("call_limit"));
}
