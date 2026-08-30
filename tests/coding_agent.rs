use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::path::Path;

use ansi::Harness;
use ansi::capability::{Capability, CapabilityId, CapabilityOutcome, SessionContext, ToolContract};
use ansi::effect::{EffectEvent, EffectId, EffectOutcome, EffectTarget, RetryPolicy};
use ansi::provider::conversation::{
    AssistantMessage, Conversation, ConversationCursor, ConversationMessage, ToolCall,
    ToolResultMessage, UserMessage,
};
use ansi::provider::model::{
    CancellationToken, ConversationModel, ModelError, ModelEventSink, ModelGeneration, ModelOutput,
    ModelRequest, ModelRequestMetadata, ModelRequestMode, ModelToolDefinition,
};
use ansi::runtime::agent::{
    AgentState, CodingAgent, CodingAgentError, CodingAgentEvent, CodingAgentEventSink,
    CodingStepOutcome, PromptPreview, RecoveryConfig,
};
use ansi::runtime::context::{Prompt, PromptError, PromptTransform};
use ansi::runtime::session::SessionEvent;
use ansi::semantic::action::{Action, Bash, Read};
use ansi::semantic::observation::Observation;
use ansi::surface::builtin::CLAUDE_TOOL_NAMES;
use ansi::surface::presentation::StructuredTool;
use ansi::surface::profile::{ModelProfile, claude, pi};
use ansi::world::filesystem::{FilesystemProvider, FilesystemWorld};
use ansi::{SchemaConstraintMode, StaticSchemaCompiler};
use serde_json::json;
use tempfile::TempDir;

#[derive(Debug, Clone)]
struct RequestRecord {
    prompt: Prompt,
    cursor: ConversationCursor,
    tool_names: Vec<String>,
    system_prompt: String,
    last_result_is_error: Option<bool>,
}

#[derive(Debug)]
struct ScriptedConversationModel {
    outputs: VecDeque<Result<ModelOutput, ModelError>>,
    requests: Vec<RequestRecord>,
}

struct RejectStartedEffect;

struct IgnoreEvents;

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

impl CodingAgentEventSink for IgnoreEvents {
    fn emit(&mut self, _event: CodingAgentEvent) {}
}

impl ScriptedConversationModel {
    fn new(outputs: Vec<Result<ModelOutput, ModelError>>) -> Self {
        Self {
            outputs: outputs.into(),
            requests: Vec::new(),
        }
    }
}

impl ConversationModel for ScriptedConversationModel {
    fn prepare_request(
        &self,
        prompt: &Prompt,
        mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        let metadata = ModelRequestMetadata::new("scripted", "test", json!({"mode": mode}));
        let payload = json!({
            "system_prompt": prompt.system_prompt(),
            "conversation": prompt.conversation(),
            "tools": prompt.tools(),
            "mode": mode,
        });
        Ok(ModelRequest::new(metadata, mode, prompt.clone(), payload))
    }

    fn generate<'a>(
        &'a mut self,
        request: &'a ModelRequest,
        _events: &'a mut dyn ModelEventSink,
        _cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async move {
            let prompt = request.prompt();
            self.requests.push(RequestRecord {
                prompt: prompt.clone(),
                cursor: prompt.conversation().cursor(),
                tool_names: prompt
                    .tools()
                    .iter()
                    .map(|definition| definition.name().to_owned())
                    .collect(),
                system_prompt: prompt.system_prompt().to_owned(),
                last_result_is_error: prompt.conversation().messages().last().and_then(|message| {
                    match message {
                        ConversationMessage::ToolResult(result) => Some(result.is_error()),
                        ConversationMessage::User(_) | ConversationMessage::Assistant(_) => None,
                    }
                }),
            });
            self.outputs.pop_front().unwrap_or_else(|| {
                Err(ModelError::InvalidResponse {
                    message: "script exhausted".to_owned(),
                })
            })
        })
    }
}

fn output(message: AssistantMessage) -> Result<ModelOutput, ModelError> {
    Ok(ModelOutput {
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
    outputs: Vec<Result<ModelOutput, ModelError>>,
) -> CodingAgent<ScriptedConversationModel> {
    CodingAgent::with_profile(
        ScriptedConversationModel::new(outputs),
        FilesystemWorld::new(workspace.path()).unwrap(),
        "Fix the workspace.",
        ModelProfile::claude_code(),
    )
    .unwrap()
}

const LARGE_CAPABILITY_ID: &str = "test.large_result";
const LARGE_CAPABILITY_TOOL: &str = "LargeCapability";

struct LargeResultCapability;

impl Capability for LargeResultCapability {
    fn contract(&self) -> ToolContract {
        ToolContract::new(
            CapabilityId::new(LARGE_CAPABILITY_ID),
            json!({"type": "object", "additionalProperties": false}),
        )
    }

    fn execute(
        &self,
        _context: &SessionContext,
        _arguments: serde_json::Value,
    ) -> CapabilityOutcome {
        CapabilityOutcome::success(format!("CAPABILITY_SENTINEL_{}", "c".repeat(320)))
    }
}

fn compaction_harness() -> Harness {
    let capability = StructuredTool::new(
        CapabilityId::new(LARGE_CAPABILITY_ID),
        ModelToolDefinition::new(
            LARGE_CAPABILITY_TOOL,
            "Returns a large deterministic test result.",
            json!({"type": "object", "additionalProperties": false}),
        ),
    );
    let profile = ModelProfile::new("compaction", "Exercise prompt compaction.")
        .bind(claude::read())
        .bind(claude::write())
        .bind(claude::edit())
        .bind(claude::grep())
        .bind(claude::bash())
        .bind(capability);
    Harness::builder()
        .world(FilesystemProvider)
        .capability(LargeResultCapability)
        .default_profile(profile)
        .build()
        .unwrap()
}

fn tool_result<'a>(conversation: &'a Conversation, tool_call_id: &str) -> &'a ToolResultMessage {
    for message in conversation.messages() {
        match message {
            ConversationMessage::ToolResult(result) if result.tool_call_id() == tool_call_id => {
                return result;
            }
            ConversationMessage::User(_)
            | ConversationMessage::Assistant(_)
            | ConversationMessage::ToolResult(_) => {}
        }
    }
    panic!("missing result for {tool_call_id}");
}

fn assert_trim_stub(result: &ToolResultMessage, semantic_action: &str) {
    let content = result.content().to_ascii_lowercase();
    assert!(content.contains("trim"));
    assert!(content.contains(&semantic_action.to_ascii_lowercase()));
    assert!(content.contains("recover") || content.contains("rerun"));
}

#[test]
fn prompt_preserves_exact_system_conversation_and_tool_order() {
    let conversation = Conversation::new("Inspect the workspace.").unwrap();
    let tools = vec![
        ModelToolDefinition::new(
            "second",
            "Second tool.",
            json!({"type": "object", "properties": {}}),
        ),
        ModelToolDefinition::new(
            "first",
            "First tool.",
            json!({"type": "object", "properties": {}}),
        ),
    ];

    let prompt = Prompt::new("Exact system text.", conversation.clone(), tools.clone());

    assert_eq!(prompt.system_prompt(), "Exact system text.");
    assert_eq!(prompt.conversation(), &conversation);
    assert_eq!(prompt.tools(), tools.as_slice());
    assert_eq!(prompt.tools()[0].name(), "second");
    assert_eq!(prompt.tools()[1].name(), "first");
}

#[test]
fn oversized_read_results_truncate_on_a_character_boundary() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("wide.txt"), "\u{e9}".repeat(60_000)).unwrap();
    let mut agent = agent(
        &workspace,
        vec![
            output(AssistantMessage::new(
                "Reading a wide file.",
                vec![call("wide_read", "Read", json!({"file_path": "wide.txt"}))],
            )),
            output(AssistantMessage::text("Done.")),
        ],
    );

    let CodingStepOutcome::Continue { tool_errors, .. } = agent.step().unwrap() else {
        panic!("the read should continue the turn");
    };

    assert_eq!(tool_errors, 0);
    let result = tool_result(agent.conversation(), "wide_read");
    assert!(result.content().ends_with("[Output truncated]."));
    assert!(result.content().len() < 100_100);
}

#[test]
fn preview_prompt_is_pure_and_matches_the_next_dispatched_prompt() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![output(AssistantMessage::text("Complete."))],
    );
    let knowledge = agent.knowledge().clone();
    let conversation = agent.conversation().clone();
    let model_conversation = agent.model_conversation().clone();
    let events = agent.session_events().to_vec();
    let state = agent.state();
    let active_skills = agent.active_skills().to_vec();
    let resource_reads = agent.skill_resource_reads().to_vec();

    let preview: PromptPreview = agent.preview_prompt().unwrap();

    assert_eq!(agent.knowledge(), &knowledge);
    assert_eq!(agent.conversation(), &conversation);
    assert_eq!(agent.model_conversation(), &model_conversation);
    assert_eq!(agent.session_events(), events.as_slice());
    assert_eq!(agent.state(), state);
    assert_eq!(agent.active_skills(), active_skills.as_slice());
    assert_eq!(agent.skill_resource_reads(), resource_reads.as_slice());
    assert_eq!(preview.prompt().conversation(), &model_conversation);
    assert!(preview.estimated_input_tokens() > 0);

    agent.step().unwrap();

    assert_eq!(preview.prompt(), &agent.model().requests[0].prompt);
    assert_eq!(preview.prompt(), agent.model_attempts()[0].request.prompt());
    assert_eq!(
        preview.action_domain(),
        &agent.model_attempts()[0].action_domain
    );
    assert_eq!(preview.schema_mode(), agent.model_attempts()[0].schema_mode);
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
fn successful_generation_records_one_attempt_and_one_response_fact() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![output(AssistantMessage::text("Complete."))],
    );

    assert_eq!(
        agent.step().unwrap(),
        CodingStepOutcome::Finished { message_index: 1 }
    );
    let [attempt] = agent.model_attempts() else {
        panic!("one successful dispatch should prepare one attempt");
    };
    let [response] = agent.model_responses() else {
        panic!("one successful dispatch should record one accepted response");
    };
    assert_eq!(&response.attempt_id, attempt.id());
    assert_eq!(response.message.content(), "Complete.");
    assert_eq!(response.usage, None);
    assert_eq!(response.timing, None);
    assert_eq!(agent.conversation().messages().len(), 2);

    let mut response_events = 0;
    for event in agent.session_events() {
        if let SessionEvent::ModelResponded(recorded) = event {
            response_events += 1;
            assert_eq!(recorded, response);
        }
    }
    assert_eq!(response_events, 1);
}

#[test]
fn normalized_session_has_no_trace_or_turn_shadow_events() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![output(AssistantMessage::text("Complete."))],
    );

    agent.step().unwrap();

    let events = serde_json::to_string(agent.session_events()).unwrap();
    assert!(!events.contains("trace_appended"));
    assert!(!events.contains("turn_recorded"));
    for event in agent.session_events() {
        if let SessionEvent::MessageAppended(ConversationMessage::Assistant(_message)) = event {
            panic!("accepted assistant responses must be owned by ModelResponded");
        }
    }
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
    let prompt = agent.model_attempts()[1].request.prompt();
    assert_eq!(prompt.conversation().messages().len(), 2);
    let ConversationMessage::User(summary) = &prompt.conversation().messages()[0] else {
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

#[test]
fn structural_trim_changes_only_eligible_historical_read_and_search_results() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(
        workspace.path().join("large.txt"),
        format!("READ_SENTINEL_{}\n", "r".repeat(320)),
    )
    .unwrap();
    std::fs::write(
        workspace.path().join("search.txt"),
        format!("needle SEARCH_SENTINEL_{}\n", "s".repeat(320)),
    )
    .unwrap();
    std::fs::write(
        workspace.path().join("edit.txt"),
        format!("before EDIT_SENTINEL_{}\n", "e".repeat(320)),
    )
    .unwrap();
    std::fs::write(
        workspace.path().join("current.txt"),
        format!("CURRENT_SENTINEL_{}\n", "n".repeat(320)),
    )
    .unwrap();
    let first = AssistantMessage::new(
        "Inspecting historical inputs.",
        vec![
            call("old_read", "Read", json!({"file_path": "large.txt"})),
            call(
                "old_search",
                "Grep",
                json!({
                    "pattern": "needle",
                    "path": "search.txt",
                    "output_mode": "content"
                }),
            ),
            call(
                "old_write",
                "Write",
                json!({"file_path": "created.txt", "content": "written"}),
            ),
            call(
                "old_bash",
                "Bash",
                json!({"command": format!("printf BASH_SENTINEL_{}", "b".repeat(320))}),
            ),
            call("old_capability", LARGE_CAPABILITY_TOOL, json!({})),
            call("old_unknown", "Unknown", json!({})),
            call("old_edit_read", "Read", json!({"file_path": "edit.txt"})),
        ],
    );
    let outputs = vec![
        output(first),
        output(AssistantMessage::new(
            "Editing.",
            vec![call(
                "old_edit",
                "Edit",
                json!({
                    "file_path": "edit.txt",
                    "old_string": "before",
                    "new_string": "after"
                }),
            )],
        )),
        output(AssistantMessage::text("Historical exchange complete.")),
        output(AssistantMessage::new(
            "Reading the current exchange.",
            vec![call(
                "current_read",
                "Read",
                json!({"file_path": "current.txt"}),
            )],
        )),
        output(AssistantMessage::text("Current exchange complete.")),
    ];
    let harness = compaction_harness();
    let session = harness.session(workspace.path(), None).unwrap();
    let mut agent = session
        .into_agent(
            ScriptedConversationModel::new(outputs),
            "Exercise structural compaction.",
        )
        .unwrap();

    for _step in 0..2 {
        let CodingStepOutcome::Continue { .. } = agent.step().unwrap() else {
            panic!("historical action turns should continue");
        };
    }
    let CodingStepOutcome::Finished { .. } = agent.step().unwrap() else {
        panic!("the historical exchange should finish");
    };
    agent.submit_user("Start the protected exchange.").unwrap();
    let CodingStepOutcome::Continue { .. } = agent.step().unwrap() else {
        panic!("the current read should continue");
    };
    assert!(agent.context_transforms().is_empty());

    let canonical_before = agent.conversation().clone();
    let model_before = agent.model_conversation().clone();
    let event_cursor = agent.session_event_cursor();
    let mut agent = agent.with_prompt_transform(PromptTransform::StructuralTrim {
        max_content_chars: 80,
    });
    let preview = agent.preview_prompt().unwrap();
    let repeated = agent.preview_prompt().unwrap();

    assert_eq!(preview, repeated);
    assert_eq!(agent.session_event_cursor(), event_cursor);
    assert!(agent.context_transforms().is_empty());
    assert_eq!(agent.conversation(), &canonical_before);
    assert_eq!(agent.model_conversation(), &model_before);
    let projected = preview.prompt().conversation();
    assert_eq!(projected.pending_tool_results(), 0);
    let Some(ConversationMessage::User(_user)) = projected.messages().first() else {
        panic!("a transformed conversation should still begin with a user message");
    };

    for (tool_call_id, semantic_action) in [
        ("old_read", "read"),
        ("old_search", "search"),
        ("old_edit_read", "read"),
    ] {
        let original = tool_result(&canonical_before, tool_call_id);
        let trimmed = tool_result(projected, tool_call_id);
        assert!(
            original.content().chars().count() > 80,
            "{tool_call_id} should exceed the structural-trim threshold: {:?}",
            original.content()
        );
        assert_ne!(trimmed.content(), original.content());
        assert_eq!(trimmed.tool_call_id(), original.tool_call_id());
        assert_eq!(trimmed.tool_name(), original.tool_name());
        assert_eq!(trimmed.is_error(), original.is_error());
        assert_trim_stub(trimmed, semantic_action);
    }
    for tool_call_id in [
        "old_write",
        "old_bash",
        "old_capability",
        "old_unknown",
        "old_edit",
        "current_read",
    ] {
        assert_eq!(
            tool_result(projected, tool_call_id),
            tool_result(&canonical_before, tool_call_id)
        );
    }
    assert!(tool_result(&canonical_before, "old_bash").content().len() > 80);
    assert!(
        tool_result(&canonical_before, "old_capability")
            .content()
            .len()
            > 80
    );
    assert!(tool_result(&canonical_before, "old_unknown").is_error());
    assert!(
        tool_result(&canonical_before, "current_read")
            .content()
            .len()
            > 80
    );

    let CodingStepOutcome::Finished { .. } = agent.step().unwrap() else {
        panic!("the transformed turn should finish");
    };
    let [transform] = agent.context_transforms() else {
        panic!("the changed prompt should record one context transform");
    };
    assert_eq!(transform.source(), &model_before);
    assert_eq!(transform.replacement(), projected);
    assert_eq!(transform.producer(), "PromptStructuralTrim");
    assert_eq!(transform.version(), "v1");
    assert_eq!(transform.parameters(), &json!({"max_content_chars": 80}));
    assert_eq!(
        agent.model_attempts().last().unwrap().request.prompt(),
        preview.prompt()
    );
    assert_eq!(
        &agent.conversation().messages()[..canonical_before.messages().len()],
        canonical_before.messages()
    );
    let mut transform_position = None;
    let mut attempt_position = None;
    for (position, event) in agent.session_events()[event_cursor..].iter().enumerate() {
        if let SessionEvent::ContextTransformed(recorded) = event {
            transform_position = Some(position);
            assert_eq!(recorded, transform);
        }
        if let SessionEvent::ModelAttemptPrepared(attempt) = event {
            attempt_position = Some(position);
            assert_eq!(attempt.request.prompt(), preview.prompt());
        }
    }
    let Some(transform_position) = transform_position else {
        panic!("the automatic transform event should be present");
    };
    let Some(attempt_position) = attempt_position else {
        panic!("the prepared attempt event should be present");
    };
    assert!(transform_position < attempt_position);

    let events = agent.session_events().to_vec();
    let session = harness.session(workspace.path(), None).unwrap();
    let mut replayed = session
        .into_agent(
            ScriptedConversationModel::new(Vec::new()),
            "Exercise structural compaction.",
        )
        .unwrap()
        .with_prompt_transform(PromptTransform::StructuralTrim {
            max_content_chars: 80,
        });
    replayed.apply_session_events(&events).unwrap();
    assert_eq!(replayed.conversation(), agent.conversation());
    assert_eq!(replayed.model_conversation(), agent.model_conversation());
    agent
        .submit_user("Compare the replayed next prompt.")
        .unwrap();
    replayed
        .submit_user("Compare the replayed next prompt.")
        .unwrap();
    assert_eq!(
        replayed.preview_prompt().unwrap().prompt(),
        agent.preview_prompt().unwrap().prompt()
    );
}

#[test]
fn drop_oldest_removes_complete_exchanges_in_order_and_records_the_exact_policy() {
    let workspace = TempDir::new().unwrap();
    let first_assistant = format!("FIRST_ASSISTANT_{}", "a".repeat(480));
    let second_user = format!("SECOND_USER_{}", "u".repeat(480));
    let second_assistant = format!("SECOND_ASSISTANT_{}", "z".repeat(480));
    let latest_user = "LATEST_USER_PROTECTED";
    let mut agent = agent(
        &workspace,
        vec![
            output(AssistantMessage::text(first_assistant.as_str())),
            output(AssistantMessage::text(second_assistant.as_str())),
            output(AssistantMessage::text("Latest answer.")),
        ],
    );

    let CodingStepOutcome::Finished { .. } = agent.step().unwrap() else {
        panic!("the first exchange should finish");
    };
    agent.submit_user(&second_user).unwrap();
    let CodingStepOutcome::Finished { .. } = agent.step().unwrap() else {
        panic!("the second exchange should finish");
    };
    agent.submit_user(latest_user).unwrap();

    let full_preview = agent.preview_prompt().unwrap();
    let mut expected = Conversation::new(second_user.as_str()).unwrap();
    expected
        .push_assistant(AssistantMessage::text(second_assistant.as_str()))
        .unwrap();
    expected.push_user(UserMessage::new(latest_user)).unwrap();
    let expected_prompt = Prompt::new(
        full_preview.prompt().system_prompt(),
        expected.clone(),
        full_preview.prompt().tools().to_vec(),
    );
    let max_tokens = expected_prompt.estimated_tokens();
    assert!(max_tokens < full_preview.estimated_input_tokens());
    let canonical_before = agent.conversation().clone();
    let model_before = agent.model_conversation().clone();
    let event_cursor = agent.session_event_cursor();
    let mut agent = agent.with_prompt_transform(PromptTransform::DropOldest { max_tokens });

    let preview = agent.preview_prompt().unwrap();

    assert_eq!(preview.prompt().conversation(), &expected);
    assert_eq!(preview.estimated_input_tokens(), max_tokens);
    assert_eq!(agent.session_event_cursor(), event_cursor);
    assert!(agent.context_transforms().is_empty());
    assert_eq!(agent.conversation(), &canonical_before);
    assert_eq!(agent.model_conversation(), &model_before);
    assert_eq!(preview.prompt().conversation().pending_tool_results(), 0);
    let Some(ConversationMessage::User(user)) = preview.prompt().conversation().messages().first()
    else {
        panic!("drop-oldest must retain a complete user-led exchange");
    };
    assert_eq!(user.content(), second_user.as_str());
    let Some(ConversationMessage::User(user)) = preview.prompt().conversation().messages().last()
    else {
        panic!("drop-oldest must retain the latest user exchange");
    };
    assert_eq!(user.content(), latest_user);

    let CodingStepOutcome::Finished { .. } = agent.step().unwrap() else {
        panic!("the transformed latest exchange should finish");
    };
    let [transform] = agent.context_transforms() else {
        panic!("dropping an exchange should record one transform");
    };
    assert_eq!(transform.source(), &model_before);
    assert_eq!(transform.replacement(), &expected);
    assert_eq!(transform.producer(), "PromptDropOldest");
    assert_eq!(transform.version(), "v1");
    assert_eq!(
        transform.parameters(),
        &json!({
            "max_tokens": max_tokens,
            "estimated_tokens_before": full_preview.estimated_input_tokens(),
            "estimated_tokens_after": max_tokens,
        })
    );
    assert_eq!(
        agent.model_attempts().last().unwrap().request.prompt(),
        preview.prompt()
    );
    assert_eq!(
        &agent.conversation().messages()[..canonical_before.messages().len()],
        canonical_before.messages()
    );
    let mut transform_position = None;
    let mut attempt_position = None;
    for (position, event) in agent.session_events()[event_cursor..].iter().enumerate() {
        if let SessionEvent::ContextTransformed(recorded) = event {
            transform_position = Some(position);
            assert_eq!(recorded, transform);
        }
        if let SessionEvent::ModelAttemptPrepared(attempt) = event {
            attempt_position = Some(position);
            assert_eq!(attempt.request.prompt(), preview.prompt());
        }
    }
    let Some(transform_position) = transform_position else {
        panic!("the drop transform event should be present");
    };
    let Some(attempt_position) = attempt_position else {
        panic!("the drop attempt event should be present");
    };
    assert!(transform_position < attempt_position);
}

#[test]
fn structural_trim_replaces_completed_rounds_of_the_only_exchange() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(
        workspace.path().join("first.txt"),
        format!("FIRST_SENTINEL_{}\n", "f".repeat(320)),
    )
    .unwrap();
    std::fs::write(
        workspace.path().join("second.txt"),
        format!("SECOND_SENTINEL_{}\n", "s".repeat(320)),
    )
    .unwrap();
    let mut agent = agent(
        &workspace,
        vec![
            output(AssistantMessage::new(
                "Reading the first file.",
                vec![call(
                    "first_read",
                    "Read",
                    json!({"file_path": "first.txt"}),
                )],
            )),
            output(AssistantMessage::new(
                "Reading the second file.",
                vec![call(
                    "second_read",
                    "Read",
                    json!({"file_path": "second.txt"}),
                )],
            )),
            output(AssistantMessage::text("Done.")),
        ],
    )
    .with_prompt_transform(PromptTransform::StructuralTrim {
        max_content_chars: 80,
    });

    for _round in 0..2 {
        let CodingStepOutcome::Continue { .. } = agent.step().unwrap() else {
            panic!("each read should continue the turn");
        };
    }
    assert!(
        agent.context_transforms().is_empty(),
        "the in-flight round must not be trimmed"
    );

    let preview = agent.preview_prompt().unwrap();

    let conversation = preview.prompt().conversation();
    assert_trim_stub(tool_result(conversation, "first_read"), "read");
    assert!(
        tool_result(conversation, "second_read")
            .content()
            .contains("SECOND_SENTINEL")
    );
    let Some(ConversationMessage::User(user)) = conversation.messages().first() else {
        panic!("the task message must remain first");
    };
    assert_eq!(user.content(), "Fix the workspace.");

    let CodingStepOutcome::Finished { .. } = agent.step().unwrap() else {
        panic!("the final answer should finish the turn");
    };
    let [transform] = agent.context_transforms() else {
        panic!("trimming the completed round should record one transform");
    };
    assert_eq!(transform.producer(), "PromptStructuralTrim");
    assert_trim_stub(
        tool_result(agent.model_conversation(), "first_read"),
        "read",
    );
    assert!(
        tool_result(agent.conversation(), "first_read")
            .content()
            .contains("FIRST_SENTINEL")
    );
}

#[test]
fn drop_oldest_removes_completed_rounds_of_the_only_exchange_and_protects_the_in_flight_round() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(
        workspace.path().join("first.txt"),
        format!("FIRST_SENTINEL_{}\n", "f".repeat(320)),
    )
    .unwrap();
    std::fs::write(
        workspace.path().join("second.txt"),
        format!("SECOND_SENTINEL_{}\n", "s".repeat(320)),
    )
    .unwrap();
    let mut agent = agent(
        &workspace,
        vec![
            output(AssistantMessage::new(
                "Reading the first file.",
                vec![call(
                    "first_read",
                    "Read",
                    json!({"file_path": "first.txt"}),
                )],
            )),
            output(AssistantMessage::new(
                "Reading the second file.",
                vec![call(
                    "second_read",
                    "Read",
                    json!({"file_path": "second.txt"}),
                )],
            )),
            output(AssistantMessage::text("Done.")),
        ],
    );
    for _round in 0..2 {
        let CodingStepOutcome::Continue { .. } = agent.step().unwrap() else {
            panic!("each read should continue the turn");
        };
    }
    let full = agent.preview_prompt().unwrap();
    let messages = full.prompt().conversation().messages();
    let mut expected_messages = vec![messages[0].clone()];
    expected_messages.extend_from_slice(&messages[3..]);
    let expected = Conversation::from_messages(expected_messages).unwrap();
    let expected_prompt = Prompt::new(
        full.prompt().system_prompt(),
        expected.clone(),
        full.prompt().tools().to_vec(),
    );
    let max_tokens = expected_prompt.estimated_tokens();
    assert!(max_tokens < full.estimated_input_tokens());

    let mut tight = agent.with_prompt_transform(PromptTransform::DropOldest {
        max_tokens: max_tokens - 1,
    });
    let error = tight.preview_prompt().unwrap_err();
    let CodingAgentError::Prompt(PromptError::BudgetTooSmall {
        required_tokens, ..
    }) = error
    else {
        panic!("the in-flight round must be protected: {error:?}");
    };
    assert_eq!(required_tokens, max_tokens);

    let mut agent = tight.with_prompt_transform(PromptTransform::DropOldest { max_tokens });
    let preview = agent.preview_prompt().unwrap();
    assert_eq!(preview.prompt().conversation(), &expected);
    assert!(
        tool_result(preview.prompt().conversation(), "second_read")
            .content()
            .contains("SECOND_SENTINEL")
    );

    let CodingStepOutcome::Finished { .. } = agent.step().unwrap() else {
        panic!("the final answer should finish the turn");
    };
    let [transform] = agent.context_transforms() else {
        panic!("dropping the completed round should record one transform");
    };
    assert_eq!(transform.producer(), "PromptDropOldest");
    assert_eq!(transform.replacement(), &expected);
    assert_eq!(agent.conversation().messages()[..5], messages[..5]);
}

#[test]
fn drop_oldest_that_already_fits_emits_no_identity_transform() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![output(AssistantMessage::text("Complete."))],
    );
    let full = agent.preview_prompt().unwrap();
    let max_tokens = full.estimated_input_tokens();
    let mut agent = agent.with_prompt_transform(PromptTransform::DropOldest { max_tokens });

    let preview = agent.preview_prompt().unwrap();

    assert_eq!(preview.prompt(), full.prompt());
    assert!(agent.context_transforms().is_empty());
    agent.step().unwrap();
    assert!(agent.context_transforms().is_empty());
}

#[test]
fn structural_trim_with_no_oversized_historical_result_emits_no_identity_transform() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(
        &workspace,
        vec![output(AssistantMessage::text("Complete."))],
    )
    .with_prompt_transform(PromptTransform::StructuralTrim {
        max_content_chars: 80,
    });
    let full = agent.preview_prompt().unwrap();

    assert!(agent.context_transforms().is_empty());
    agent.step().unwrap();

    assert!(agent.context_transforms().is_empty());
    assert_eq!(agent.model_attempts()[0].request.prompt(), full.prompt());
}

#[test]
fn impossible_prompt_budget_is_typed_and_leaves_the_session_unchanged() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(&workspace, vec![output(AssistantMessage::text("Unused."))])
        .with_prompt_transform(PromptTransform::DropOldest { max_tokens: 1 });
    let knowledge = agent.knowledge().clone();
    let conversation = agent.conversation().clone();
    let model_conversation = agent.model_conversation().clone();
    let events = agent.session_events().to_vec();
    let state = agent.state();

    let error = agent.preview_prompt().unwrap_err();
    let CodingAgentError::Prompt(PromptError::BudgetTooSmall {
        max_tokens: 1,
        required_tokens,
    }) = error
    else {
        panic!("an impossible preview budget should return the typed prompt error");
    };
    assert!(required_tokens > 1);
    assert_eq!(agent.knowledge(), &knowledge);
    assert_eq!(agent.conversation(), &conversation);
    assert_eq!(agent.model_conversation(), &model_conversation);
    assert_eq!(agent.session_events(), events.as_slice());
    assert_eq!(agent.state(), state);
    assert!(agent.context_transforms().is_empty());
    assert!(agent.model_attempts().is_empty());
    assert!(agent.model_failures().is_empty());
    assert!(agent.model_responses().is_empty());
    assert!(agent.model().requests.is_empty());

    let error = agent.step().unwrap_err();
    let CodingAgentError::Prompt(PromptError::BudgetTooSmall {
        max_tokens: 1,
        required_tokens: step_required_tokens,
    }) = error
    else {
        panic!("an impossible dispatched budget should return the typed prompt error");
    };
    assert_eq!(step_required_tokens, required_tokens);
    assert_eq!(agent.knowledge(), &knowledge);
    assert_eq!(agent.conversation(), &conversation);
    assert_eq!(agent.model_conversation(), &model_conversation);
    assert_eq!(agent.session_events(), events.as_slice());
    assert_eq!(agent.state(), state);
    assert!(agent.context_transforms().is_empty());
    assert!(agent.model_attempts().is_empty());
    assert!(agent.model_failures().is_empty());
    assert!(agent.model_responses().is_empty());
    assert!(agent.model().requests.is_empty());
}

fn known_file(
    agent: &CodingAgent<ScriptedConversationModel>,
    path: &str,
) -> ansi::semantic::refs::FileRef {
    agent
        .knowledge()
        .files()
        .values()
        .find(|file| file.path() == Path::new(path))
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
        agent.knowledge().fresh_snapshot(file).unwrap().contents(),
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
    let [execution] = agent.action_executions() else {
        panic!("one lowered call should record one action execution");
    };
    assert_eq!(&execution.attempt_id, agent.model_attempts()[0].id());
    assert_eq!(execution.tool_call_id, "bash_1");
    let Action::Bash(_) = &execution.action else {
        panic!("the execution should retain the lowered bash action");
    };
    let trajectory = agent.trajectory();
    let turn = &trajectory.turns()[0];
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
    assert_eq!(&execution.observations, observations);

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
            ansi::runtime::session::SessionEvent::ModelAttemptPrepared(invocation) => {
                let _ = invocation;
            }
            ansi::runtime::session::SessionEvent::ModelAttemptFailed(failure) => {
                let _ = failure;
            }
            ansi::runtime::session::SessionEvent::ModelResponded(response) => {
                let _ = response;
            }
            ansi::runtime::session::SessionEvent::ActionExecuted(execution) => {
                let _ = execution;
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
    let trajectory = agent.trajectory();
    assert_eq!(
        trajectory.turns()[0].schema_mode,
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

    let trajectory = agent.trajectory();
    let turn = &trajectory.turns()[0];
    assert_eq!(turn.schema_mode, SchemaConstraintMode::Static);
    assert_eq!(turn.action_domain, agent.action_domain());
    assert_eq!(turn.surface, agent.tool_definitions());
    let attempt = agent.model_attempts()[0].clone();
    let encoded = serde_json::to_vec(&attempt).unwrap();
    let decoded: ansi::runtime::trajectory::ModelAttempt =
        serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded, attempt);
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
    let [first_attempt, second_attempt, successful_attempt] = agent.model_attempts() else {
        panic!("two retries and one success should prepare three attempts");
    };
    assert_eq!(first_attempt.number, 1);
    assert_eq!(second_attempt.number, 2);
    assert_eq!(successful_attempt.number, 3);
    let [first_failure, second_failure] = agent.model_failures() else {
        panic!("the two rejected attempts should each record one failure");
    };
    assert_eq!(&first_failure.attempt_id, first_attempt.id());
    assert_eq!(&second_failure.attempt_id, second_attempt.id());
    assert!(first_failure.retryable);
    assert!(second_failure.retryable);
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

    assert_eq!(agent.step(), Err(CodingAgentError::Model(failure.clone())));
    assert_eq!(agent.conversation().cursor(), initial);
    assert_eq!(agent.model().requests.len(), 1);
    let [attempt] = agent.model_attempts() else {
        panic!("the failed dispatch should retain its prepared attempt");
    };
    let [recorded] = agent.model_failures() else {
        panic!("one failed prepared attempt should record one failure");
    };
    assert_eq!(&recorded.attempt_id, attempt.id());
    assert!(!recorded.retryable);
    assert_eq!(recorded.error, failure.to_string());

    let mut failure_events = 0;
    for event in agent.session_events() {
        if let SessionEvent::ModelAttemptFailed(event_failure) = event {
            failure_events += 1;
            assert_eq!(event_failure, recorded);
        }
    }
    assert_eq!(failure_events, 1);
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
fn replayed_projection_matches_live_facts_and_derived_trajectory() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("payload.txt"), "payload\n").unwrap();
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

    let continued = agent.step().unwrap();
    let CodingStepOutcome::Continue {
        tool_results: 1,
        tool_errors: 0,
    } = continued
    else {
        panic!("the read turn should produce one successful result");
    };
    let finished = agent.step().unwrap();
    let CodingStepOutcome::Finished { message_index: 3 } = finished else {
        panic!("the terminal response should finish the replay fixture");
    };
    let live_trajectory = agent.trajectory();
    assert_eq!(live_trajectory.turns().len(), 2);

    let mut replayed = crate::agent(&workspace, Vec::new());
    replayed
        .apply_session_events(agent.session_events())
        .unwrap();

    assert_eq!(replayed.conversation(), agent.conversation());
    assert_eq!(replayed.model_conversation(), agent.model_conversation());
    assert_eq!(replayed.knowledge(), agent.knowledge());
    assert_eq!(replayed.model_attempts(), agent.model_attempts());
    assert_eq!(replayed.model_failures(), agent.model_failures());
    assert_eq!(replayed.model_responses(), agent.model_responses());
    assert_eq!(replayed.action_executions(), agent.action_executions());
    assert_eq!(replayed.trajectory(), live_trajectory);
}

#[test]
fn released_session_events_keep_absolute_cursors() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(&workspace, Vec::new());
    let released_cursor = agent.session_event_cursor();
    let retained_event = SessionEvent::StateChanged(AgentState::AwaitingUser);
    agent
        .apply_session_events(std::slice::from_ref(&retained_event))
        .unwrap();
    let end_cursor = agent.session_event_cursor();

    agent.release_session_events(released_cursor).unwrap();

    assert_eq!(agent.session_event_cursor(), end_cursor);
    assert_eq!(
        agent.session_events(),
        std::slice::from_ref(&retained_event)
    );
    assert_eq!(
        agent.session_events_since(released_cursor).unwrap(),
        vec![retained_event]
    );
    assert!(matches!(
        agent.session_events_since(released_cursor - 1),
        Err(CodingAgentError::JournalCursorMismatch { .. })
    ));
    assert!(matches!(
        agent.session_events_since(end_cursor + 1),
        Err(CodingAgentError::JournalCursorMismatch { .. })
    ));
    assert!(matches!(
        agent.release_session_events(released_cursor - 1),
        Err(CodingAgentError::JournalCursorMismatch { .. })
    ));
    assert!(matches!(
        agent.release_session_events(end_cursor + 1),
        Err(CodingAgentError::JournalCursorMismatch { .. })
    ));
}

#[test]
fn persisted_session_events_advance_projection_without_retaining_payloads() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(&workspace, Vec::new());
    let bootstrap_cursor = agent.session_event_cursor();
    assert!(matches!(
        agent.apply_persisted_session_events(&[SessionEvent::TurnStarted(99)]),
        Err(CodingAgentError::JournalCursorMismatch { .. })
    ));
    assert_eq!(agent.session_event_cursor(), bootstrap_cursor);
    assert_eq!(agent.state(), AgentState::Running);
    agent.release_session_events(bootstrap_cursor).unwrap();
    let persisted = [
        SessionEvent::StateChanged(AgentState::AwaitingUser),
        SessionEvent::TurnStarted(7),
    ];

    agent.apply_persisted_session_events(&persisted).unwrap();

    assert_eq!(agent.state(), AgentState::AwaitingUser);
    assert!(agent.session_events().is_empty());
    assert_eq!(
        agent.session_event_cursor(),
        bootstrap_cursor + persisted.len()
    );
    assert_eq!(
        agent
            .session_events_since(agent.session_event_cursor())
            .unwrap(),
        Vec::new()
    );
    assert!(matches!(
        agent.session_events_since(bootstrap_cursor),
        Err(CodingAgentError::JournalCursorMismatch { .. })
    ));
}

#[test]
fn released_projection_discards_heavy_facts_but_retains_prompt_trim_state() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(
        workspace.path().join("large.txt"),
        format!("LARGE_HISTORY_{}\n", "x".repeat(200_000)),
    )
    .unwrap();
    let mut agent = agent(
        &workspace,
        vec![
            Err(ModelError::Transport {
                message: "retry the historical read".into(),
            }),
            output(AssistantMessage::new(
                "Reading.",
                vec![call(
                    "historical_read",
                    "Read",
                    json!({"file_path": "large.txt"}),
                )],
            )),
            output(AssistantMessage::text("Historical read complete.")),
            output(AssistantMessage::text("Continued.")),
        ],
    )
    .with_prompt_transform(PromptTransform::StructuralTrim {
        max_content_chars: 80,
    });

    let CodingStepOutcome::Continue { .. } = agent.step().unwrap() else {
        panic!("the read should continue the first exchange")
    };
    let first_exchange_cursor = agent.session_event_cursor();
    let CodingStepOutcome::Finished { .. } = agent.step().unwrap() else {
        panic!("the second response should finish the first exchange")
    };
    assert_eq!(agent.model_failures().len(), 1);
    let retained_attempt = agent.model_attempts().last().unwrap().clone();
    let retained_response = agent.model_responses().last().unwrap().clone();

    agent.release_session_events(first_exchange_cursor).unwrap();

    assert_eq!(
        agent.model_attempts(),
        std::slice::from_ref(&retained_attempt)
    );
    assert_eq!(
        agent.model_responses(),
        std::slice::from_ref(&retained_response)
    );
    assert!(agent.model_failures().is_empty());
    assert!(agent.action_executions().is_empty());
    assert!(agent.effect_events().is_empty());
    assert!(agent.context_transforms().is_empty());
    assert!(agent.user_actions().is_empty());

    agent.submit_user("Use the historical evidence.").unwrap();
    let preview = agent.preview_prompt().unwrap();
    assert_trim_stub(
        tool_result(preview.prompt().conversation(), "historical_read"),
        "read",
    );
    let CodingStepOutcome::Finished { .. } = agent.step().unwrap() else {
        panic!("the continued exchange should finish")
    };
    assert_eq!(agent.context_transforms().len(), 1);

    let file = known_file(&agent, "large.txt");
    let mut sink = IgnoreEvents;
    agent
        .execute_user_action(
            Action::Read(Read {
                file,
                offset: None,
                limit: None,
            }),
            &mut sink,
        )
        .unwrap();
    assert_eq!(agent.user_actions().len(), 1);
    let retained_bytes = retained_history_bytes(&agent);
    assert!(retained_bytes > 400_000);
    let end_cursor = agent.session_event_cursor();

    agent.release_session_events(end_cursor).unwrap();

    assert!(agent.session_events().is_empty());
    assert!(agent.model_attempts().is_empty());
    assert!(agent.model_failures().is_empty());
    assert!(agent.model_responses().is_empty());
    assert!(agent.action_executions().is_empty());
    assert!(agent.effect_events().is_empty());
    assert!(agent.context_transforms().is_empty());
    assert!(agent.user_actions().is_empty());
    assert!(retained_history_bytes(&agent) < 128);
}

#[test]
fn persisted_replay_compacts_projection_and_preserves_structural_trim() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(
        workspace.path().join("large.txt"),
        format!("PERSISTED_HISTORY_{}\n", "p".repeat(200_000)),
    )
    .unwrap();
    let mut source = agent(
        &workspace,
        vec![
            output(AssistantMessage::new(
                "Reading.",
                vec![call(
                    "persisted_read",
                    "Read",
                    json!({"file_path": "large.txt"}),
                )],
            )),
            output(AssistantMessage::text("Done.")),
        ],
    );
    source.step().unwrap();
    source.step().unwrap();
    let persisted = source.session_events().to_vec();

    let mut replayed = agent(&workspace, Vec::new());
    let bootstrap_cursor = replayed.session_event_cursor();
    replayed.release_session_events(bootstrap_cursor).unwrap();
    replayed.apply_persisted_session_events(&persisted).unwrap();

    assert_eq!(replayed.conversation(), source.conversation());
    assert_eq!(replayed.model_conversation(), source.model_conversation());
    assert_eq!(replayed.knowledge(), source.knowledge());
    assert!(replayed.session_events().is_empty());
    assert!(replayed.model_attempts().is_empty());
    assert!(replayed.model_failures().is_empty());
    assert!(replayed.model_responses().is_empty());
    assert!(replayed.action_executions().is_empty());
    assert!(replayed.effect_events().is_empty());
    assert!(replayed.context_transforms().is_empty());
    assert!(replayed.user_actions().is_empty());

    let mut source = source.with_prompt_transform(PromptTransform::StructuralTrim {
        max_content_chars: 80,
    });
    let mut replayed = replayed.with_prompt_transform(PromptTransform::StructuralTrim {
        max_content_chars: 80,
    });
    source.submit_user("Use the persisted evidence.").unwrap();
    replayed.submit_user("Use the persisted evidence.").unwrap();
    let source_prompt = source.preview_prompt().unwrap();
    let replayed_prompt = replayed.preview_prompt().unwrap();
    assert_eq!(replayed_prompt.prompt(), source_prompt.prompt());
    assert_trim_stub(
        tool_result(replayed_prompt.prompt().conversation(), "persisted_read"),
        "read",
    );
}

#[test]
fn released_and_persisted_effects_retain_interrupted_state_only() {
    let workspace = TempDir::new().unwrap();
    let mut agent = agent(&workspace, Vec::new());
    let bootstrap_cursor = agent.session_event_cursor();
    agent.release_session_events(bootstrap_cursor).unwrap();
    let id = EffectId::user_action(42);
    let persisted = [
        SessionEvent::EffectRecorded(EffectEvent::Planned {
            id: id.clone(),
            target: EffectTarget::Action(Action::Bash(Bash {
                command: "true".into(),
                timeout_millis: None,
            })),
            retry_policy: RetryPolicy::Unsafe,
        }),
        SessionEvent::EffectRecorded(EffectEvent::Started { id: id.clone() }),
    ];

    agent.apply_persisted_session_events(&persisted).unwrap();

    assert!(agent.effect_events().is_empty());
    agent.recover_interrupted_effects();
    let [EffectEvent::Ambiguous { id: ambiguous }] = agent.effect_events() else {
        panic!("the released started effect should recover as one retained ambiguity")
    };
    assert_eq!(ambiguous, &id);
    let cursor = agent.session_event_cursor();
    agent.release_session_events(cursor).unwrap();
    assert!(agent.effect_events().is_empty());
    agent.recover_interrupted_effects();
    assert!(agent.effect_events().is_empty());
}

fn retained_history_bytes(agent: &CodingAgent<ScriptedConversationModel>) -> usize {
    let mut encoded = Vec::new();
    ciborium::into_writer(
        &(
            agent.session_events(),
            agent.model_attempts(),
            agent.model_failures(),
            agent.model_responses(),
            agent.action_executions(),
            agent.effect_events(),
            agent.context_transforms(),
            agent.user_actions(),
        ),
        &mut encoded,
    )
    .unwrap();
    encoded.len()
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
