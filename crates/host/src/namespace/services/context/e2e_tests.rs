//! End-to-end integration tests for `/context/ctl`, `/context/objects/`,
//! intra-turn compaction, cross-turn persistence, fork inheritance, and session
//! confinement.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use ansi_agent::{
    AGENT_COMPACTION_PRODUCER, AbortSignal, AgentError, AgentInvocation, AgentObserver,
    AgentRunner, CapabilityExecutor, CapabilityInvocation, ContextState, ContextStateProvider,
    DraftRecorder, ModelGateway, ModelInput, ModelOutput, ModelRequest, PromptEnvironment,
    PromptTransform, bash_capability,
};
use ansi_dispatch::Dispatch;
use ansi_journal::{DraftEvent, Event};
use ansi_ninep::Client;
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use crate::context_state::{session_allowed_objects, session_context_state};
use crate::journal_read::SharedReaders;
use crate::services::context::{ContextBackend, ContextRunMeta};
use crate::services::namespace::Namespace;
use crate::timeline::{FORK_EVENT, SessionHistory, session_history};
use crate::{ProjectRevision, Runtime, SystemClock, UuidIdSource};

struct ScriptedModel {
    turns: VecDeque<ModelOutput>,
    recorded_inputs: Arc<Mutex<Vec<ModelInput>>>,
}

impl ModelGateway for ScriptedModel {
    fn generate<'a>(
        &'a mut self,
        input: &'a ModelInput,
        _request: &'a ModelRequest,
        _observer: &'a mut dyn AgentObserver,
        _abort: &'a dyn AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<ModelOutput, AgentError>> + 'a>> {
        Box::pin(async move {
            self.recorded_inputs.lock().unwrap().push(input.clone());
            self.turns
                .pop_front()
                .ok_or_else(|| AgentError::model("no scripted turn left"))
        })
    }
}

type ToolHandler = Box<dyn FnMut(&str) -> Result<Map<String, Value>, AgentError>>;

struct ClosureToolExecutor {
    handler: ToolHandler,
}

impl CapabilityExecutor for ClosureToolExecutor {
    fn execute<'a>(
        &'a mut self,
        invocation: &'a CapabilityInvocation,
        _abort: &'a dyn AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<Map<String, Value>, AgentError>> + 'a>> {
        Box::pin(async move {
            let cmd = invocation
                .params
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("");
            (self.handler)(cmd)
        })
    }
}

struct NamespaceObserver {
    session_id: String,
    namespace: Arc<Namespace>,
}

impl AgentObserver for NamespaceObserver {
    fn context_prepared(
        &mut self,
        prompt: &ansi_agent::PromptBuild,
        invocation: &AgentInvocation,
    ) -> Result<(), AgentError> {
        self.namespace
            .publish_context(&self.session_id, prompt, invocation)
            .map_err(|error| AgentError::model(error.to_string()))
    }

    fn observe(&mut self, _observation: ansi_agent::Observation) {}
}

struct NamespaceContextProvider {
    session_id: String,
    namespace: Arc<Namespace>,
}

impl ContextStateProvider for NamespaceContextProvider {
    fn context_state(&mut self) -> Result<ContextState, AgentError> {
        self.namespace
            .context_state(&self.session_id)
            .map_err(|error| AgentError::prompt(error.to_string()))
    }
}

struct RuntimeRecorder {
    sink: crate::runtime::AgentEventSink,
}

impl DraftRecorder for RuntimeRecorder {
    fn record(&mut self, event_id: &str, draft: &DraftEvent) -> Result<String, AgentError> {
        self.sink.record(event_id, draft)
    }

    fn record_trace(&mut self, trace: &ansi_agent::TraceBatch) -> Result<(), AgentError> {
        self.sink.record_trace(trace)
    }
}

fn tool_call_output(call_id: &str, command: &str) -> ModelOutput {
    ModelOutput {
        message: serde_json::from_value(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": call_id,
                "type": "function",
                "function": {
                    "name": "bash",
                    "arguments": json!({"command": command}).to_string(),
                },
            }],
        }))
        .unwrap(),
        telemetry: Map::new(),
        streamed_content: false,
    }
}

fn final_output(text: &str) -> ModelOutput {
    ModelOutput {
        message: serde_json::from_value(json!({
            "role": "assistant",
            "content": text,
        }))
        .unwrap(),
        telemetry: Map::new(),
        streamed_content: false,
    }
}

fn ok_bash(text: &str) -> Map<String, Value> {
    serde_json::from_value(json!({
        "ok": true,
        "content": [{"type": "text", "text": text}],
    }))
    .unwrap()
}

fn make_invocation(
    session_id: &str,
    run_id: &str,
    turn_id: &str,
    objective: &str,
    timeline: Vec<Map<String, Value>>,
    transform: PromptTransform,
) -> AgentInvocation {
    AgentInvocation {
        objective: objective.to_owned(),
        timeline,
        system_prompt: Some("You are a concise assistant.".to_owned()),
        allowed_capabilities: vec!["ansi.bash".parse().unwrap()],
        model_name: Some("test-model".to_owned()),
        model_api: Some(ansi_agent::ModelApi::ChatCompletions),
        session_id: Some(session_id.to_owned()),
        run_id: Some(run_id.to_owned()),
        turn_id: Some(turn_id.to_owned()),
        environment: PromptEnvironment {
            working_directory: "/workspace".to_owned(),
            calendar_date: "2026-11-25".to_owned(),
        },
        prompt_transform: transform,
        ..AgentInvocation::default()
    }
}

#[tokio::test]
async fn end_to_end_intra_turn_cross_turn_fork_restore_and_session_confinement() {
    let temp = TempDir::new().unwrap();
    let db = temp.path().join("ansi.sqlite");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let agent = crate::builtin_agent::built_in_agent(None, ansi_interpreter::StepBudget::Unlimited)
        .unwrap();
    let mut agents = std::collections::BTreeMap::new();
    agents.insert(agent.slug.clone(), agent);
    let revision = ProjectRevision::from_agents(&workspace, agents).unwrap();
    let runtime = Runtime::start_without_agents_for_test(&db, revision).unwrap();
    let sink = runtime.event_sink_for_test();
    let namespace = Namespace::new().unwrap();
    let readers = Arc::new(SharedReaders::new(db.clone()));
    namespace
        .set_context_backend(ContextBackend {
            sink: sink.clone(),
            readers: Arc::clone(&readers),
        })
        .unwrap();

    let session_id = "session-ctx-e2e";
    let peer_session_id = "session-ctx-peer";
    let binding = namespace.binding(session_id).unwrap();
    let peer_binding = namespace.binding(peer_session_id).unwrap();
    let socket = namespace.server.socket().to_path_buf();

    // Seed Turn 1 user message event in the journal so Turn 2's session_timeline includes it.
    let turn1_user_event_id = "evt-turn-1";
    sink.record(
        turn1_user_event_id,
        &DraftEvent {
            event_type: ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED.to_owned(),
            source: "user".to_owned(),
            payload: serde_json::from_value(json!({"message": "Inspect big log and compact it"}))
                .unwrap(),
            idempotency_key: Some(turn1_user_event_id.to_owned()),
            caused_by: None,
            session_id: Some(session_id.to_owned()),
            run_id: None,
            turn_id: Some("turn-1".to_owned()),
        },
    )
    .unwrap();

    namespace
        .begin_context(
            session_id,
            ContextState::default(),
            ContextRunMeta {
                run_id: Some("run-1".to_owned()),
                turn_id: Some("turn-1".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

    let big_payload = format!("UNIQUE_RAW_PAYLOAD_{}", "Z".repeat(2000));
    let recorded_turn1_inputs = Arc::new(Mutex::new(Vec::new()));
    let mut gateway = ScriptedModel {
        turns: VecDeque::from([
            // Step 1: produce a large tool output.
            tool_call_output("call-big-1", "generate_big_output"),
            // Step 2: produce a second small tool output we will pin.
            tool_call_output("call-keep-2", "generate_pinned_output"),
            // Step 3: inspect /context/current.json + pins.json, test refusals, compact step 1,
            // pin step 2, and page in elided step 1 raw bytes from /context/objects/<id>.
            tool_call_output("call-compact-3", "manage_context"),
            // Step 4: model receives compacted prompt and returns final answer.
            final_output("Compacted step 1 and retained step 2."),
        ]),
        recorded_inputs: Arc::clone(&recorded_turn1_inputs),
    };

    let shared_summary_id = Arc::new(Mutex::new(String::new()));
    let shared_elided_tool_id = Arc::new(Mutex::new(String::new()));
    let shared_pinned_tool_id = Arc::new(Mutex::new(String::new()));
    let summary_id_out = Arc::clone(&shared_summary_id);
    let elided_id_out = Arc::clone(&shared_elided_tool_id);
    let pinned_id_out = Arc::clone(&shared_pinned_tool_id);
    let big_payload_clone = big_payload.clone();
    let socket_clone = socket.clone();
    let binding_clone = binding.clone();
    let peer_binding_clone = peer_binding.clone();

    let mut executor = ClosureToolExecutor {
        handler: Box::new(move |cmd| match cmd {
            "generate_big_output" => Ok(ok_bash(&big_payload_clone)),
            "generate_pinned_output" => Ok(ok_bash("KEEP_THIS_CRITICAL_FACT")),
            "manage_context" => {
                let mut client = Client::connect(&socket_clone, &binding_clone).unwrap();
                let mut peer = Client::connect(&socket_clone, &peer_binding_clone).unwrap();

                let current: Value =
                    serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
                let pins: Value =
                    serde_json::from_slice(&client.read("context/pins.json").unwrap()).unwrap();
                let components = current["components"].as_array().unwrap();
                assert!(current["tokens"]["estimated_input"].as_u64().unwrap() > 400);

                // Find harness-pinned objective and the step 1 / step 2 components.
                let harness_id = pins["pins"][0]["component_object_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let step1_asst = components
                    .iter()
                    .find(|c| {
                        c["kind"] == "assistant_message"
                            && c["message"]["tool_calls"]
                                .as_array()
                                .is_some_and(|calls| calls[0]["id"] == "call-big-1")
                    })
                    .unwrap()["object_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let step1_tool = components
                    .iter()
                    .find(|c| {
                        c["kind"] == "tool_result"
                            && c["data"]["source_tool_call_id"] == "call-big-1"
                    })
                    .unwrap()["object_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let step2_tool = components
                    .iter()
                    .find(|c| {
                        c["kind"] == "tool_result"
                            && c["data"]["source_tool_call_id"] == "call-keep-2"
                    })
                    .unwrap()["object_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();

                // 6a. Refusal: compact harness-pinned component.
                assert!(
                    client
                        .call(
                            "context/ctl",
                            format!(
                                "{{\"op\":\"compact\",\"components\":[\"{harness_id}\"],\"summary\":\"illegal\"}}\n"
                            )
                            .as_bytes()
                        )
                        .is_err()
                );
                // 6b. Refusal: split assistant tool-call / tool-result pair.
                assert!(
                    client
                        .call(
                            "context/ctl",
                            format!(
                                "{{\"op\":\"compact\",\"components\":[\"{step1_asst}\"],\"summary\":\"split\"}}\n"
                            )
                            .as_bytes()
                        )
                        .is_err()
                );

                // 2a. Compact step 1 exchange (completed mid-turn exchange).
                let compact_reply: Value = serde_json::from_slice(
                    &client
                        .call(
                            "context/ctl",
                            format!(
                                "{{\"op\":\"compact\",\"components\":[\"{step1_asst}\",\"{step1_tool}\"],\"summary\":\"Step 1 printed 2000 Zs.\"}}\n"
                            )
                            .as_bytes(),
                        )
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(compact_reply["ok"], true);
                let sum_id = compact_reply["object_id"].as_str().unwrap().to_owned();

                // 2b. Pin step 2 tool result.
                let pin_reply: Value = serde_json::from_slice(
                    &client
                        .call(
                            "context/ctl",
                            format!(
                                "{{\"op\":\"pin\",\"object_id\":\"{step2_tool}\",\"reason\":\"critical fact\"}}\n"
                            )
                            .as_bytes(),
                        )
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(pin_reply["ok"], true);

                // 4. Page in elided step 1 raw bytes without uncompacting.
                let raw_elided = String::from_utf8(
                    client
                        .read(&format!("context/objects/{step1_tool}"))
                        .unwrap(),
                )
                .unwrap();
                assert!(raw_elided.contains(&big_payload_clone));

                // 6c. Peer session cannot read our object ID over /context/objects/.
                assert!(
                    peer.read(&format!("context/objects/{step1_tool}")).is_err(),
                    "peer session must be refused access to another session's object"
                );

                *summary_id_out.lock().unwrap() = sum_id;
                *elided_id_out.lock().unwrap() = step1_tool;
                *pinned_id_out.lock().unwrap() = step2_tool;
                Ok(ok_bash("compacted and pinned"))
            }
            other => Err(AgentError::tool(format!("unexpected command: {other}"))),
        }),
    };

    let capabilities = vec![bash_capability()];
    let mut observer = NamespaceObserver {
        session_id: session_id.to_owned(),
        namespace: Arc::clone(&namespace),
    };
    let mut recorder = RuntimeRecorder { sink: sink.clone() };
    let mut context_provider = NamespaceContextProvider {
        session_id: session_id.to_owned(),
        namespace: Arc::clone(&namespace),
    };
    let mut ids = UuidIdSource::new("agent");
    let abort = crate::CancellationToken::new();
    let clock = SystemClock;

    let inv1 = make_invocation(
        session_id,
        "run-1",
        "turn-1",
        "Inspect big log and compact it",
        Vec::new(),
        PromptTransform::None,
    );
    let run1 = AgentRunner::new(
        &capabilities,
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut recorder,
        &mut ids,
        &abort,
        &clock,
    )
    .with_context_state_provider(&mut context_provider)
    .run(&inv1)
    .await
    .unwrap();
    assert_eq!(run1.final_answer, "Compacted step 1 and retained step 2.");

    let sum_id = shared_summary_id.lock().unwrap().clone();
    let elided_tool_id = shared_elided_tool_id.lock().unwrap().clone();
    let pinned_tool_id = shared_pinned_tool_id.lock().unwrap().clone();

    // 3. Verify step 4 (the very next model call in Turn 1) received the compacted prompt!
    {
        let turn1_inputs = recorded_turn1_inputs.lock().unwrap();
        assert_eq!(turn1_inputs.len(), 4);
        let step4_json = serde_json::to_string(&turn1_inputs[3].messages).unwrap();
        assert!(
            !step4_json.contains(&big_payload),
            "step 4 must not contain the elided 2000-char payload"
        );
        assert!(
            step4_json.contains("Step 1 printed 2000 Zs."),
            "step 4 must contain the agent-authored compaction summary"
        );
    }
    assert!(
        run1.trace.derivations.iter().any(|d| {
            d.derivation.producer == AGENT_COMPACTION_PRODUCER && d.derivation.output_id == sum_id
        }),
        "run1 trace must contain AgentCompaction:v1 derivation for {sum_id}"
    );

    // 5a. Start Turn 2: reconstruct timeline + context_state purely from SQLite journal!
    let dispatch = Dispatch::open_read_only_waiting(&db).unwrap();
    let turn2_cursor = dispatch
        .list_events(&ansi_journal::EventFilter {
            session_id: Some(session_id.to_owned()),
            ..Default::default()
        })
        .unwrap()
        .last()
        .and_then(|e| e.cursor)
        .unwrap();
    let SessionHistory {
        timeline: turn2_timeline,
        context_state: turn2_context,
        ..
    } = session_history(&dispatch, session_id, Some(turn2_cursor.saturating_add(1))).unwrap();
    assert_eq!(
        turn2_context,
        session_context_state(&dispatch, session_id, None).unwrap()
    );
    assert_eq!(turn2_context.compactions.len(), 1);
    assert_eq!(turn2_context.compactions[0].object_id, sum_id);
    assert_eq!(turn2_context.pins.len(), 1);
    assert_eq!(turn2_context.pins[0].object_id, pinned_tool_id);

    // Run Turn 2 (with StructuralTrim enabled to prove the agent pin survives across turns too!).
    namespace
        .begin_context(
            session_id,
            turn2_context.clone(),
            ContextRunMeta {
                run_id: Some("run-2".to_owned()),
                turn_id: Some("turn-2".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    let turn2_inputs = Arc::new(Mutex::new(Vec::new()));
    let mut turn2_gateway = ScriptedModel {
        turns: VecDeque::from([final_output("Turn 2 saw the compacted prompt.")]),
        recorded_inputs: Arc::clone(&turn2_inputs),
    };
    let mut noop_executor = ClosureToolExecutor {
        handler: Box::new(|_| Ok(ok_bash("unused"))),
    };
    let inv2 = make_invocation(
        session_id,
        "run-2",
        "turn-2",
        "Follow up after compaction",
        turn2_timeline.clone(),
        PromptTransform::StructuralTrim {
            max_content_chars: 10,
        },
    );
    AgentRunner::new(
        &capabilities,
        &mut turn2_gateway,
        &mut noop_executor,
        &mut observer,
        &mut recorder,
        &mut ids,
        &abort,
        &clock,
    )
    .with_context_state_provider(&mut context_provider)
    .run(&inv2)
    .await
    .unwrap();
    let t2_msgs = serde_json::to_string(&turn2_inputs.lock().unwrap()[0].messages).unwrap();
    assert!(
        !t2_msgs.contains(&big_payload),
        "Turn 2 must keep step 1 compacted across the current_events -> timeline transition"
    );
    assert!(
        t2_msgs.contains("Step 1 printed 2000 Zs."),
        "Turn 2 must project the Turn 1 compaction summary"
    );
    assert!(
        t2_msgs.contains("KEEP_THIS_CRITICAL_FACT"),
        "Turn 2 StructuralTrim must preserve agent-pinned step 2 output"
    );

    // 5b. Fork session at turn2_cursor: fork inherits compaction + allowed objects,
    // and later restoring on the parent does NOT mutate the fork!
    let fork_session_id = "session-ctx-fork";
    runtime
        .mutate(move |dispatch| {
            dispatch
                .append_trusted_event(Event::from_draft(
                    "evt-fork-1",
                    1_700_000_000_000,
                    DraftEvent {
                        event_type: FORK_EVENT.to_owned(),
                        source: "user".to_owned(),
                        payload: serde_json::from_value(json!({
                            "parent_session": session_id,
                            "parent_cursor": turn2_cursor,
                            "turn": 1,
                        }))
                        .unwrap(),
                        idempotency_key: None,
                        caused_by: None,
                        session_id: Some(fork_session_id.to_owned()),
                        run_id: None,
                        turn_id: None,
                    },
                ))
                .unwrap();
        })
        .unwrap();

    // Restore on parent via /context/ctl, verify parent restores original components on Turn 3
    // while fork STILL inherits the pre-restore compaction!
    let mut client = Client::connect(&socket, &binding).unwrap();
    let restore_reply: Value = serde_json::from_slice(
        &client
            .call(
                "context/ctl",
                format!("{{\"op\":\"restore\",\"object_id\":\"{sum_id}\"}}\n").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(restore_reply["ok"], true);
    let current_after_restore: Value =
        serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
    assert_eq!(current_after_restore["compactions"], json!([]));
    assert!(
        current_after_restore["components"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["object_id"] == elided_tool_id),
        "cross-turn restore must immediately reconcile current.json components"
    );

    let dispatch = Dispatch::open_read_only_waiting(&db).unwrap();
    let parent_after_restore = session_context_state(&dispatch, session_id, None).unwrap();
    assert!(parent_after_restore.compactions.is_empty());

    let fork_state = session_context_state(&dispatch, fork_session_id, None).unwrap();
    assert_eq!(fork_state.compactions.len(), 1);
    assert_eq!(fork_state.compactions[0].object_id, sum_id);
    let fork_allowed = session_allowed_objects(&dispatch, fork_session_id, None).unwrap();
    assert!(fork_allowed.contains(&elided_tool_id));

    // Fork can page in inherited elided object via /context/objects/ after cold lookup!
    let fork_binding = namespace.binding(fork_session_id).unwrap();
    let mut fork_client = Client::connect(&socket, &fork_binding).unwrap();
    let fork_elided = String::from_utf8(
        fork_client
            .read(&format!("context/objects/{elided_tool_id}"))
            .unwrap(),
    )
    .unwrap();
    assert!(fork_elided.contains(&big_payload));

    // Parent's Turn 3 (after restore) sees the full original step 1 output back in the prompt!
    let turn3_inputs = Arc::new(Mutex::new(Vec::new()));
    let mut turn3_gateway = ScriptedModel {
        turns: VecDeque::from([final_output("Restored!")]),
        recorded_inputs: Arc::clone(&turn3_inputs),
    };
    let inv3 = make_invocation(
        session_id,
        "run-3",
        "turn-3",
        "Inspect restored output",
        turn2_timeline,
        PromptTransform::None,
    );
    AgentRunner::new(
        &capabilities,
        &mut turn3_gateway,
        &mut noop_executor,
        &mut observer,
        &mut recorder,
        &mut ids,
        &abort,
        &clock,
    )
    .with_context_state_provider(&mut context_provider)
    .run(&inv3)
    .await
    .unwrap();
    let t3_msgs = serde_json::to_string(&turn3_inputs.lock().unwrap()[0].messages).unwrap();
    assert!(
        t3_msgs.contains(&big_payload),
        "after restore, original elided bytes must re-enter the projected prompt"
    );
}
