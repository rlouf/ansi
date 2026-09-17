use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ansi::host::{
    CallbackDraftRecorder, CallbackObserver, CancellationToken, Scheduler, SystemClock,
    UuidIdSource,
};
use ansi_agent::{
    AgentInvocation, AgentRunResult, AgentRunner, HttpModelGateway, HttpModelGatewayConfig,
    ModelHttpEndpoint, ModelTransportTimeouts, Observation, PromptEnvironment, RunStopReason,
    ShellExecutor, bash_capability,
};
use ansi_dispatch::{Dispatch, QueueItemStatus, RuntimeEventIdentity, route_event};
use ansi_journal::{DraftEvent, Event, EventFilter};
use ansi_manifest::{
    AgentProjectInput, EventRegistry, ExecutorProviderSpec, ImplementationFingerprint,
    compile_project, parse_agent, project_manifest,
};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

mod support;
use support::{answer_stream, object, scripted_model, tool_call_stream};

fn model_gateway(url: String) -> HttpModelGateway {
    let timeouts = ModelTransportTimeouts::new(
        Duration::from_secs(2),
        Duration::from_secs(2),
        Duration::from_secs(5),
    );
    let endpoint = ModelHttpEndpoint::new(url);
    let config = HttpModelGatewayConfig::new(Some(endpoint), None).with_timeouts(timeouts);
    HttpModelGateway::new(config).expect("the model gateway config must be valid")
}

fn invocation(capability_id: &str, base_directory: &Path) -> AgentInvocation {
    let capability_id = capability_id
        .parse()
        .expect("the test capability id must be valid");
    let base_directory = base_directory.display().to_string();
    AgentInvocation {
        objective: "Use the granted capability, then report the result.".to_owned(),
        allowed_capabilities: vec![capability_id],
        model_name: Some("unit-model".to_owned()),
        model_api: Some("chat-completions".to_owned()),
        max_tokens: 128,
        base_directory: Some(base_directory.clone()),
        environment: PromptEnvironment {
            working_directory: base_directory,
            calendar_date: "2026-08-12".to_owned(),
        },
        ..AgentInvocation::default()
    }
}

fn resolved_native(capability_id: &str) -> Vec<ansi_agent::Capability> {
    assert_eq!(capability_id, "ansi.bash", "bash is the only native tool");
    vec![bash_capability()]
}

fn event_types(result: &AgentRunResult) -> Vec<String> {
    let mut types = Vec::new();
    for event in &result.events {
        types.push(event.event_type.clone());
    }
    types
}

fn tool_result_from_request(request: &Value) -> Value {
    let messages = request["messages"]
        .as_array()
        .expect("the model request must contain messages");
    for message in messages {
        if message["role"] != "tool" {
            continue;
        }
        let content = message["content"]
            .as_str()
            .expect("the tool message content must be text");
        return serde_json::from_str(content).expect("the tool message must contain JSON");
    }
    panic!("the follow-up model request must contain a tool result")
}

fn authored_implementation(byte: u8) -> ImplementationFingerprint {
    let byte = format!("{byte:02x}");
    let hash = format!("b3:{}", byte.repeat(32));
    serde_json::from_value(Value::String(hash)).expect("the test fingerprint must be valid")
}

#[tokio::test]
async fn runner_streams_http_reads_native_file_and_finishes() {
    let temp = TempDir::new().expect("temporary directory");
    let source = temp.path().join("input.txt");
    fs::write(&source, "ready\n").expect("the source fixture must be writable");
    let responses = vec![
        tool_call_stream("call-read", "bash", json!({"command": "cat input.txt"})),
        answer_stream(&["The file says ", "ready."]),
    ];
    let (url, server) = scripted_model(responses, Duration::ZERO);
    let capabilities = resolved_native("ansi.bash");
    let invocation = invocation("ansi.bash", temp.path());
    let mut gateway = model_gateway(url);
    let mut executor = ShellExecutor::default();
    let observations = Arc::new(Mutex::new(Vec::new()));
    let captured_observations = Arc::clone(&observations);
    let mut observer = CallbackObserver::new(move |observation: Observation| {
        captured_observations
            .lock()
            .expect("the observation lock must be available")
            .push(observation);
    });
    let drafts = Arc::new(Mutex::new(Vec::new()));
    let captured_drafts = Arc::clone(&drafts);
    let mut recorder = CallbackDraftRecorder::new(move |event_id: &str, draft: &DraftEvent| {
        captured_drafts
            .lock()
            .expect("the draft lock must be available")
            .push(draft.clone());
        Ok::<String, String>(event_id.to_owned())
    });
    let mut ids = UuidIdSource::new("event");
    let abort = CancellationToken::new();
    let clock = SystemClock;

    let result = AgentRunner::new(
        &capabilities,
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut recorder,
        &mut ids,
        &abort,
        &clock,
    )
    .run(&invocation)
    .await
    .expect("the agent run must succeed");
    let requests = server.join().expect("the model fixture must finish");

    assert_eq!(result.final_answer, "The file says ready.");
    assert_eq!(result.stop_reason, Some(RunStopReason::Finished));
    assert!(result.answer_streamed);
    let observed = observations
        .lock()
        .expect("the observation lock must be available")
        .clone();
    let [
        Observation::ToolCallStarted {
            name: started,
            capability_id: started_capability,
            input,
        },
        Observation::ToolCallFinished {
            name: finished,
            capability_id: finished_capability,
            status,
            result: _,
        },
        Observation::TextDelta { text: first },
        Observation::TextDelta { text: second },
    ] = observed.as_slice()
    else {
        panic!("the run must report the tool call and both answer fragments: {observed:?}");
    };
    assert_eq!(started, "bash");
    assert_eq!(finished, "bash");
    assert_eq!(
        started_capability.as_ref().map(|id| id.as_str()),
        Some("ansi.bash")
    );
    assert_eq!(
        finished_capability.as_ref().map(|id| id.as_str()),
        Some("ansi.bash")
    );
    assert_eq!(status, "completed");
    assert!(input.contains_key("command"));
    assert_eq!(first, "The file says ");
    assert_eq!(second, "ready.");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["tools"].as_array().map(Vec::len), Some(1));
    assert_eq!(requests[0]["tools"][0]["function"]["name"], "bash");
    let tool_result = tool_result_from_request(&requests[1]);
    assert_eq!(tool_result["ok"], true);
    assert!(
        tool_result["content"][0]["text"]
            .as_str()
            .expect("the native read must return text")
            .contains("ready")
    );
    assert_eq!(
        event_types(&result),
        [
            "ansi.model_call.completed",
            "ansi.tool_call.started",
            "runtime.effect.planned",
            "runtime.effect.started",
            "ansi.tool_call.completed",
            "runtime.effect.completed",
            "ansi.model_call.completed",
        ],
    );
    assert_eq!(
        *drafts.lock().expect("the draft lock must be available"),
        result.events,
    );
    assert_eq!(
        fs::read_to_string(source).expect("the source fixture must remain readable"),
        "ready\n",
    );
}

#[tokio::test]
async fn runner_records_effect_barriers_around_native_write() {
    let temp = TempDir::new().expect("temporary directory");
    let target = temp.path().join("output.txt");
    let responses = vec![
        tool_call_stream(
            "call-write",
            "bash",
            json!({"command": "printf 'durable\\n' > output.txt"}),
        ),
        answer_stream(&["Written."]),
    ];
    let (url, server) = scripted_model(responses, Duration::ZERO);
    let capabilities = resolved_native("ansi.bash");
    let mut invocation = invocation("ansi.bash", temp.path());
    invocation.effect_scope = Some("attempt-e2e".to_owned());
    let mut gateway = model_gateway(url);
    let mut executor = ShellExecutor::default();
    let mut observer = CallbackObserver::new(|_observation: Observation| {});
    let recorded_states = Arc::new(Mutex::new(Vec::new()));
    let captured_states = Arc::clone(&recorded_states);
    let inspected_target = target.clone();
    let mut recorder = CallbackDraftRecorder::new(move |event_id: &str, draft: &DraftEvent| {
        captured_states
            .lock()
            .expect("the state lock must be available")
            .push((draft.event_type.clone(), inspected_target.exists()));
        Ok::<String, String>(event_id.to_owned())
    });
    let mut ids = UuidIdSource::new("event");
    let abort = CancellationToken::new();
    let clock = SystemClock;

    let result = AgentRunner::new(
        &capabilities,
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut recorder,
        &mut ids,
        &abort,
        &clock,
    )
    .run(&invocation)
    .await
    .expect("the agent run must succeed");
    let requests = server.join().expect("the model fixture must finish");

    assert_eq!(requests.len(), 2);
    assert_eq!(
        fs::read_to_string(&target).expect("the native write must create the target"),
        "durable\n",
    );
    assert_eq!(
        *recorded_states
            .lock()
            .expect("the state lock must be available"),
        [
            ("ansi.model_call.completed".to_owned(), false),
            ("ansi.tool_call.started".to_owned(), false),
            ("runtime.effect.planned".to_owned(), false),
            ("runtime.effect.started".to_owned(), false),
            ("ansi.tool_call.completed".to_owned(), true),
            ("runtime.effect.completed".to_owned(), true),
            ("ansi.model_call.completed".to_owned(), true),
        ],
    );
    let mut effect_key = None;
    let mut effect_count = 0;
    for event in &result.events {
        if !event.event_type.starts_with("runtime.effect.") {
            continue;
        }
        effect_count += 1;
        let key = event.payload["effect_key"]
            .as_str()
            .expect("the effect must have a key");
        assert!(key.starts_with("effect:b3:"));
        match &effect_key {
            Some(expected) => assert_eq!(key, expected),
            None => effect_key = Some(key.to_owned()),
        }
        assert_eq!(event.payload["operation"], "ansi.bash");
        assert_eq!(event.payload["semantics"], "unsafe_to_retry");
        assert_eq!(event.payload["scope"], "attempt-e2e");
        assert_eq!(event.caused_by.as_deref(), Some("call-write"));
    }
    assert_eq!(effect_count, 3);
}

#[test]
fn authored_project_routes_use_slug_order_and_exact_accepts() {
    let alpha = parse_agent(
        "alpha",
        b"---\nname: Alpha\ndescription: Alpha agent.\naccepts: [work.requested]\nsession: shared\nlocks: [repo:ansi]\n---\n",
    )
    .unwrap();
    let wildcard = parse_agent(
        "wildcard",
        b"---\nname: Wildcard\ndescription: Literal wildcard agent.\naccepts: ['work.*']\n---\n",
    )
    .unwrap();
    let disabled = parse_agent(
        "disabled",
        b"---\nname: Disabled\ndescription: Disabled agent.\nenabled: false\naccepts: [work.requested]\n---\n",
    )
    .unwrap();
    let mut events = EventRegistry::new();
    events.register("work.requested", None).unwrap();
    events.register("work.*", None).unwrap();
    let project = compile_project(AgentProjectInput {
        agents: vec![wildcard, disabled, alpha],
        events,
        skill_resources: Vec::new(),
        skill_specs: Vec::new(),
        connectors: Vec::new(),
        capabilities: Vec::new(),
        executor_providers: vec![ExecutorProviderSpec {
            id: "local".to_owned(),
            implementation: authored_implementation(5),
        }],
        model: None,
        runtime_fingerprint: authored_implementation(6),
    })
    .unwrap();
    let manifest = project_manifest(&project).unwrap();
    let routes = ansi::host::routes_from_project(&manifest).unwrap();
    let mut agent_ids = Vec::new();
    for route in &routes {
        agent_ids.push(route.agent_id());
    }
    assert_eq!(agent_ids, ["alpha", "wildcard"]);
    let event = Event {
        id: "evt_authored".to_owned(),
        event_type: "work.requested".to_owned(),
        source: "test".to_owned(),
        payload: Map::new(),
        idempotency_key: None,
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms: 1,
        cursor: None,
    };

    let decisions = route_event(&event, &routes).unwrap();

    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].agent_id(), "alpha");
    assert_eq!(decisions[0].session_id().as_str(), "agent/alpha");
    assert_eq!(decisions[0].lock_keys(), ["repo:ansi"]);
    let project_revision = manifest.id.to_string();
    assert_eq!(
        decisions[0].project_revision(),
        Some(project_revision.as_str())
    );

    let literal_wildcard = Event {
        id: "evt_literal_wildcard".to_owned(),
        event_type: "work.*".to_owned(),
        source: "test".to_owned(),
        payload: Map::new(),
        idempotency_key: None,
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms: 2,
        cursor: None,
    };
    let decisions = route_event(&literal_wildcard, &routes).unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].agent_id(), "wildcard");
    assert_eq!(
        decisions[0].session_id().as_str(),
        "agent/wildcard/evt_literal_wildcard"
    );

    let mut tampered = manifest.clone();
    tampered.agents.get_mut("alpha").unwrap().session = "per-event".to_owned();
    assert!(ansi::host::routes_from_project(&tampered).is_err());
}

#[test]
fn authored_schedule_occurrence_uses_ordinary_idempotent_dispatch_ingress() {
    let digest = parse_agent(
        "digest",
        b"---\nname: Digest\ndescription: Summarizes.\nschedules:\n  - cron: '0 8 * * *'\n    timezone: Europe/Paris\n---\nSummarize.\n",
    )
    .unwrap();
    let project = compile_project(AgentProjectInput {
        agents: vec![digest],
        events: EventRegistry::new(),
        skill_resources: Vec::new(),
        skill_specs: Vec::new(),
        connectors: Vec::new(),
        capabilities: Vec::new(),
        executor_providers: vec![ExecutorProviderSpec {
            id: "local".to_owned(),
            implementation: authored_implementation(7),
        }],
        model: None,
        runtime_fingerprint: authored_implementation(8),
    })
    .unwrap();
    let manifest = project_manifest(&project).unwrap();
    let routes = ansi::host::routes_from_project(&manifest).unwrap();
    let scheduler = Scheduler::from_project(&manifest).unwrap();
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    let mut scheduler_ids = UuidIdSource::new("scheduler");
    let now_ms = 1_786_600_830_000;

    let requested = scheduler
        .tick(&mut dispatch, now_ms, &mut scheduler_ids)
        .unwrap();

    assert_eq!(requested.len(), 1);
    let occurrence = &requested[0];
    assert_eq!(occurrence.event_type, "agent.digest.scheduled");
    assert_eq!(
        occurrence.payload,
        object(json!({
            "date": "2026-08-13",
            "timestamp": "2026-08-13T08:00:00+02:00",
        }))
    );
    assert_eq!(
        occurrence.idempotency_key.as_deref(),
        Some("schedule:digest:0 8 * * *:2026-08-13T08:00:00+02:00")
    );
    assert_eq!(
        dispatch.unrouted_ingress_events().unwrap(),
        [occurrence.id.as_str()]
    );
    let queue_items = dispatch.list_queue_items().unwrap();
    assert_eq!(queue_items.len(), 1);
    assert_eq!(queue_items[0].target_agent(), "");
    assert_eq!(queue_items[0].status(), QueueItemStatus::Pending);
    assert_eq!(
        dispatch
            .list_events(&EventFilter {
                event_type_prefix: Some("ansi.scheduler.tick.".to_owned()),
                ..EventFilter::default()
            })
            .unwrap()
            .len(),
        1
    );

    let routed = dispatch
        .route_ingress_event(
            &occurrence.id,
            &routes,
            &[RuntimeEventIdentity::new("scheduled-digest-available", now_ms + 1).unwrap()],
        )
        .unwrap();
    let retried = scheduler
        .tick(&mut dispatch, now_ms, &mut scheduler_ids)
        .unwrap();

    assert!(retried.is_empty());
    assert_eq!(routed.events().len(), 1);
    assert!(dispatch.unrouted_ingress_events().unwrap().is_empty());
    let queue_items = dispatch.list_queue_items().unwrap();
    assert_eq!(queue_items.len(), 1);
    assert_eq!(queue_items[0].target_agent(), "digest");
    assert_eq!(queue_items[0].status(), QueueItemStatus::Available);
}
