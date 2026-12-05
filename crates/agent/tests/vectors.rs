//! Shared Python and Rust agent conformance vectors.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::future::Future;
use std::path::Path;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use ansi_agent::{
    AbortReason, AbortSignal, AgentErrorKind, AgentInvocation, AgentObserver, AgentRunError,
    AgentRunResult, AgentRunner, Capability, CapabilityExecutor, CapabilityInvocation, Clock,
    DeliverySemantics, DraftRecorder, IdSource, ModelGateway, ModelInput, ModelOutput,
    ModelRequest, Observation, PromptEnvironment, PromptInput, RunStopReason, StepName,
    build_prompt,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Deserialize)]
struct PromptVectors {
    version: u64,
    environment: PromptEnvironment,
    cases: Vec<PromptCase>,
}

#[derive(Deserialize)]
struct PromptCase {
    name: String,
    input: PromptInput,
    expected: Value,
}

#[derive(Deserialize)]
struct InvocationVectors {
    version: u64,
    environment: PromptEnvironment,
    cases: Vec<InvocationCase>,
}

#[derive(Deserialize)]
struct InvocationCase {
    name: String,
    invocation: Value,
    capabilities: Vec<Capability>,
    model_script: Vec<ModelScriptTurn>,
    tool_results: HashMap<String, VecDeque<Map<String, Value>>>,
    event_ids: VecDeque<String>,
    cancelled: bool,
    #[serde(default)]
    capture_recorded_events: bool,
    expected: Value,
}

#[derive(Clone, Deserialize)]
struct ModelScriptTurn {
    message: Map<String, Value>,
    stream: Vec<ScriptedObservation>,
    telemetry: Map<String, Value>,
    #[serde(default)]
    cancel_after_return: bool,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ScriptedObservation {
    Content { text: String },
    Reasoning { text: String },
}

#[derive(Default)]
struct ScriptedGateway {
    script: VecDeque<ModelScriptTurn>,
    inputs: Vec<ModelInput>,
    cancellation: Option<Rc<Cell<Option<AbortReason>>>>,
}

impl ModelGateway for ScriptedGateway {
    fn generate<'a>(
        &'a mut self,
        input: &'a ModelInput,
        _request: &'a ModelRequest,
        observer: &'a mut dyn AgentObserver,
        _abort: &'a dyn AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<ModelOutput, ansi_agent::AgentError>> + 'a>> {
        Box::pin(async move {
            self.inputs.push(input.clone());
            let Some(turn) = self.script.pop_front() else {
                return Err(ansi_agent::AgentError::model(
                    "scripted model response is missing",
                ));
            };
            let mut streamed_content = false;
            for observation in turn.stream {
                match observation {
                    ScriptedObservation::Content { text } => {
                        streamed_content = true;
                        observer.observe(Observation::TextDelta { text });
                    }
                    ScriptedObservation::Reasoning { text } => {
                        observer.observe(Observation::ReasoningDelta { text });
                    }
                }
            }
            if turn.cancel_after_return
                && let Some(cancellation) = &self.cancellation
            {
                cancellation.set(Some(AbortReason::Cancelled));
            }
            Ok(ModelOutput {
                message: turn.message,
                telemetry: turn.telemetry,
                streamed_content,
            })
        })
    }
}

#[derive(Default)]
struct ScriptedExecutor {
    results: HashMap<String, VecDeque<Map<String, Value>>>,
    calls: Vec<RecordedInvocation>,
    recorded_drafts: Rc<RefCell<Vec<ansi_journal::DraftEvent>>>,
    capture_recorded_events: bool,
}

#[derive(Clone, Serialize)]
struct RecordedInvocation {
    capability_id: ansi_agent::CapabilityId,
    params: Map<String, Value>,
    base_directory: Option<String>,
    effect_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recorded_event_types: Option<Vec<String>>,
}

impl CapabilityExecutor for ScriptedExecutor {
    fn execute<'a>(
        &'a mut self,
        invocation: &'a CapabilityInvocation,
        _abort: &'a dyn AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<Map<String, Value>, ansi_agent::AgentError>> + 'a>>
    {
        Box::pin(async move {
            let recorded_event_types = if self.capture_recorded_events {
                let mut event_types = Vec::new();
                for draft in self.recorded_drafts.borrow().iter() {
                    event_types.push(draft.event_type.clone());
                }
                Some(event_types)
            } else {
                None
            };
            self.calls.push(RecordedInvocation {
                capability_id: invocation.capability_id.clone(),
                params: invocation.params.clone(),
                base_directory: invocation.base_directory.clone(),
                effect_key: invocation.effect_key.clone(),
                recorded_event_types,
            });
            let id = invocation.capability_id.as_str();
            let Some(results) = self.results.get_mut(id) else {
                return Err(ansi_agent::AgentError::tool(
                    "scripted capability result is missing",
                ));
            };
            let Some(result) = results.pop_front() else {
                return Err(ansi_agent::AgentError::tool(
                    "scripted capability result is exhausted",
                ));
            };
            Ok(result)
        })
    }
}

struct AbortReturningExecutor {
    trigger: Option<Rc<Cell<Option<AbortReason>>>>,
    observed: Option<AbortReason>,
}

impl CapabilityExecutor for AbortReturningExecutor {
    fn execute<'a>(
        &'a mut self,
        _invocation: &'a CapabilityInvocation,
        abort: &'a dyn AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<Map<String, Value>, ansi_agent::AgentError>> + 'a>>
    {
        Box::pin(async move {
            if let Some(trigger) = &self.trigger {
                trigger.set(Some(AbortReason::Cancelled));
            }
            self.observed = abort.reason();
            Err(ansi_agent::AgentError::tool("tool execution stopped"))
        })
    }
}

#[derive(Default)]
struct RecordingObserver {
    observations: Vec<Observation>,
    contexts: Vec<ModelInput>,
}

impl AgentObserver for RecordingObserver {
    fn context_prepared(
        &mut self,
        prompt: &ansi_agent::PromptBuild,
        _invocation: &AgentInvocation,
    ) -> Result<(), ansi_agent::AgentError> {
        self.contexts.push(prompt.model_input.clone());
        Ok(())
    }

    fn observe(&mut self, observation: Observation) {
        self.observations.push(observation);
    }
}

struct RecordingDrafts {
    events: Rc<RefCell<Vec<ansi_journal::DraftEvent>>>,
}

struct RejectingDrafts {
    event_type: &'static str,
}

impl DraftRecorder for RejectingDrafts {
    fn record(
        &mut self,
        event_id: &str,
        event: &ansi_journal::DraftEvent,
    ) -> Result<String, ansi_agent::AgentError> {
        if event.event_type == self.event_type {
            return Err(ansi_agent::AgentError::durability(
                "durable event sink rejected the draft",
            ));
        }
        Ok(event_id.to_owned())
    }
}

impl Default for RecordingDrafts {
    fn default() -> Self {
        RecordingDrafts {
            events: Rc::new(RefCell::new(Vec::new())),
        }
    }
}

impl DraftRecorder for RecordingDrafts {
    fn record(
        &mut self,
        event_id: &str,
        event: &ansi_journal::DraftEvent,
    ) -> Result<String, ansi_agent::AgentError> {
        self.events.borrow_mut().push(event.clone());
        Ok(event_id.to_owned())
    }
}

struct ScriptedIds {
    values: VecDeque<String>,
}

impl IdSource for ScriptedIds {
    fn next_id(&mut self) -> Result<String, ansi_agent::AgentError> {
        let Some(id) = self.values.pop_front() else {
            return Err(ansi_agent::AgentError::identity(
                "scripted event id is missing",
            ));
        };
        Ok(id)
    }
}

struct FixedAbort {
    reason: Option<AbortReason>,
}

impl AbortSignal for FixedAbort {
    fn reason(&self) -> Option<AbortReason> {
        self.reason
    }
}

struct CountingAbort {
    calls: Cell<usize>,
    reason: AbortReason,
}

impl AbortSignal for CountingAbort {
    fn reason(&self) -> Option<AbortReason> {
        self.calls.set(self.calls.get() + 1);
        Some(self.reason)
    }
}

struct SharedAbort {
    reason: Rc<Cell<Option<AbortReason>>>,
}

impl AbortSignal for SharedAbort {
    fn reason(&self) -> Option<AbortReason> {
        self.reason.get()
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now_millis(&self) -> i64 {
        100_000
    }
}

struct CrossingDeadlineClock {
    calls: Cell<usize>,
}

struct ToolDeadlineClock {
    calls: Cell<usize>,
}

impl Clock for ToolDeadlineClock {
    fn now_millis(&self) -> i64 {
        let calls = self.calls.get();
        self.calls.set(calls + 1);
        if calls < 2 { 99 } else { 101 }
    }
}

impl Clock for CrossingDeadlineClock {
    fn now_millis(&self) -> i64 {
        let calls = self.calls.get();
        self.calls.set(calls + 1);
        if calls == 0 { 99 } else { 101 }
    }
}

#[derive(Default)]
struct AbortAwareGateway {
    observed: Option<AbortReason>,
}

#[derive(Default)]
struct SuccessfulDeadlineCrossingGateway {
    observed: Option<AbortReason>,
}

impl ModelGateway for SuccessfulDeadlineCrossingGateway {
    fn generate<'a>(
        &'a mut self,
        _input: &'a ModelInput,
        _request: &'a ModelRequest,
        _observer: &'a mut dyn AgentObserver,
        abort: &'a dyn AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<ModelOutput, ansi_agent::AgentError>> + 'a>> {
        Box::pin(async move {
            self.observed = abort.reason();
            Ok(ModelOutput {
                message: json!({"content": "done"}).as_object().unwrap().clone(),
                telemetry: Map::new(),
                streamed_content: false,
            })
        })
    }
}

impl ModelGateway for AbortAwareGateway {
    fn generate<'a>(
        &'a mut self,
        _input: &'a ModelInput,
        _request: &'a ModelRequest,
        _observer: &'a mut dyn AgentObserver,
        abort: &'a dyn AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<ModelOutput, ansi_agent::AgentError>> + 'a>> {
        Box::pin(async move {
            self.observed = abort.reason();
            Err(ansi_agent::AgentError::model("model request stopped"))
        })
    }
}

struct ScriptedRun {
    result: Result<AgentRunResult, AgentRunError>,
    gateway: ScriptedGateway,
    executor: ScriptedExecutor,
    _drafts: RecordingDrafts,
    ids: ScriptedIds,
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

fn vectors(name: &str) -> Value {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let path = workspace.join("spec/vectors/agent").join(name);
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn invocation() -> AgentInvocation {
    AgentInvocation {
        objective: "Exercise the agent loop.".to_owned(),
        environment: PromptEnvironment {
            working_directory: "/workspace/ansi".to_owned(),
            calendar_date: "2026-08-12".to_owned(),
        },
        ..AgentInvocation::default()
    }
}

fn capability(schema: Value, delivery_semantics: Option<DeliverySemantics>) -> Capability {
    Capability {
        id: "test.lookup".parse().unwrap(),
        description: "Look up a value.".to_owned(),
        input_schema: schema.as_object().unwrap().clone(),
        delivery_semantics,
    }
}

fn model_turn(message: Value) -> ModelScriptTurn {
    ModelScriptTurn {
        message: message.as_object().unwrap().clone(),
        stream: Vec::new(),
        telemetry: Map::new(),
        cancel_after_return: false,
    }
}

fn tool_call(id: &str, name: &str, arguments: &str) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {"name": name, "arguments": arguments},
    })
}

fn scripted_run(
    invocation: &AgentInvocation,
    capabilities: &[Capability],
    model_script: Vec<ModelScriptTurn>,
    tool_results: HashMap<String, VecDeque<Map<String, Value>>>,
    event_ids: Vec<&str>,
) -> ScriptedRun {
    let mut gateway = ScriptedGateway {
        script: VecDeque::from(model_script),
        inputs: Vec::new(),
        cancellation: None,
    };
    let mut executor = ScriptedExecutor {
        results: tool_results,
        calls: Vec::new(),
        recorded_drafts: Rc::new(RefCell::new(Vec::new())),
        capture_recorded_events: false,
    };
    let mut observer = RecordingObserver::default();
    let mut drafts = RecordingDrafts::default();
    executor.recorded_drafts = Rc::clone(&drafts.events);
    let mut values = VecDeque::new();
    for event_id in event_ids {
        values.push_back(event_id.to_owned());
    }
    let mut ids = ScriptedIds { values };
    let abort = FixedAbort { reason: None };
    let clock = FixedClock;
    let runner = AgentRunner::new(
        capabilities,
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut drafts,
        &mut ids,
        &abort,
        &clock,
    );
    let result = block_on(runner.run(invocation));
    assert_eq!(observer.contexts, gateway.inputs);
    ScriptedRun {
        result,
        gateway,
        executor,
        _drafts: drafts,
        ids,
    }
}

#[test]
fn shared_prompt_vectors_match_python_ground_truth() {
    let vectors: PromptVectors = serde_json::from_value(vectors("prompts.json")).unwrap();
    assert_eq!(vectors.version, 2);
    let mut refreshed = Vec::new();
    for case in vectors.cases {
        let actual =
            serde_json::to_value(build_prompt(&case.input, &vectors.environment).unwrap()).unwrap();
        if std::env::var_os("ANSI_UPDATE_AGENT_VECTORS").is_some() {
            refreshed.push((case.name, actual));
            continue;
        }
        assert_eq!(actual, case.expected, "prompt case {}", case.name);
    }
    if !refreshed.is_empty() {
        write_expected("prompts.json", &refreshed);
    }
}

#[test]
fn prompt_input_defaults_match_the_model_request_defaults() {
    let input = PromptInput::default();

    assert_eq!(input.tool_choice, json!("auto"));
    assert_eq!(input.max_tokens, 8_192);
}

#[test]
fn shared_invocation_vectors_match_python_ground_truth() {
    let vectors: InvocationVectors = serde_json::from_value(vectors("invocations.json")).unwrap();
    assert_eq!(vectors.version, 2);
    let mut refreshed_observations = Vec::new();
    for case in vectors.cases.into_iter().filter(|case| {
        !matches!(
            case.name.as_str(),
            "wait_stop"
                | "effect_scope_falls_back_to_queue_item"
                | "control_timestamp_validation"
                | "content_query_transform_and_finish"
        )
    }) {
        let InvocationCase {
            name,
            mut invocation,
            capabilities,
            model_script,
            tool_results,
            event_ids,
            cancelled,
            capture_recorded_events,
            expected,
        } = case;
        invocation["environment"] = serde_json::to_value(&vectors.environment).unwrap();
        let invocation: AgentInvocation = serde_json::from_value(invocation).unwrap();
        let mut gateway = ScriptedGateway {
            script: VecDeque::from(model_script),
            inputs: Vec::new(),
            cancellation: None,
        };
        let mut executor = ScriptedExecutor {
            results: tool_results,
            calls: Vec::new(),
            recorded_drafts: Rc::new(RefCell::new(Vec::new())),
            capture_recorded_events,
        };
        let mut observer = RecordingObserver::default();
        let mut drafts = RecordingDrafts::default();
        executor.recorded_drafts = Rc::clone(&drafts.events);
        let mut ids = ScriptedIds { values: event_ids };
        let reason = Rc::new(Cell::new(if cancelled {
            Some(AbortReason::Cancelled)
        } else {
            None
        }));
        gateway.cancellation = Some(Rc::clone(&reason));
        let abort = SharedAbort {
            reason: Rc::clone(&reason),
        };
        let clock = FixedClock;
        let runner = AgentRunner::new(
            &capabilities,
            &mut gateway,
            &mut executor,
            &mut observer,
            &mut drafts,
            &mut ids,
            &abort,
            &clock,
        );
        let (aborted, abort_reason, result) = match block_on(runner.run(&invocation)) {
            Ok(result) => (false, Value::Null, result),
            Err(AgentRunError::Aborted(aborted)) => (
                true,
                serde_json::to_value(aborted.reason).unwrap(),
                aborted.result,
            ),
            Err(AgentRunError::Failed(error)) => {
                panic!("invocation case {name} failed: {error}")
            }
        };
        assert!(
            ids.values.is_empty(),
            "unused ids in invocation case {name}"
        );
        assert_eq!(
            *drafts.events.borrow(),
            result.events,
            "recorded drafts in case {name}"
        );
        let actual = json!({
            "aborted": aborted,
            "abort_reason": abort_reason,
            "final_answer": result.final_answer,
            "final_object_id": result.final_object_id,
            "stop_reason": result.stop_reason,
            "answer_streamed": result.answer_streamed,
            "telemetry": result.telemetry,
            "model_telemetry_calls": result.model_telemetry_calls,
            "events": result.events,
            "observations": observer.observations,
            "requests": json!([]),
            "prompt_traces": result.prompt_traces,
            "steps": result.steps,
            "model_call_count": gateway.inputs.len(),
            "executor_calls": executor.calls,
            "trace": result.trace,
        });
        if std::env::var_os("ANSI_UPDATE_AGENT_VECTORS").is_some() {
            refreshed_observations.push((name.clone(), actual));
            continue;
        }
        assert_eq!(actual, expected, "invocation case {name}");
    }
    if !refreshed_observations.is_empty() {
        write_expected("invocations.json", &refreshed_observations);
    }
}

/// Rewrites the expected payloads of the named cases in place when
/// `ANSI_UPDATE_AGENT_VECTORS` is explicitly set.
fn write_expected(name: &str, updates: &[(String, Value)]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("spec/vectors/agent")
        .join(name);
    let mut document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for case in document["cases"].as_array_mut().unwrap() {
        for (case_name, expected) in updates {
            if case["name"] == json!(case_name) {
                case["expected"] = expected.clone();
            }
        }
    }
    let mut rendered = serde_json::to_string_pretty(&document).unwrap();
    rendered.push('\n');
    fs::write(path, rendered).unwrap();
}

#[test]
fn unknown_capability_grants_are_rejected_before_model_work() {
    let mut invocation = invocation();
    invocation
        .allowed_capabilities
        .push("missing.lookup".parse().unwrap());
    let run = scripted_run(&invocation, &[], Vec::new(), HashMap::new(), Vec::new());

    let error = match run.result {
        Err(AgentRunError::Failed(error)) => error,
        Err(AgentRunError::Aborted(aborted)) => {
            panic!("unexpected abort: {}", aborted.reason)
        }
        Ok(result) => panic!("unexpected successful result: {result:?}"),
    };
    assert_eq!(error.kind, AgentErrorKind::Invocation);
    assert_eq!(error.message, "unknown capability grant: missing.lookup");
    assert!(run.gateway.inputs.is_empty());
}

#[test]
fn model_call_limit_finishes_before_polling_abort() {
    let mut invocation = invocation();
    invocation.max_model_calls = 0;
    let mut gateway = ScriptedGateway::default();
    let mut executor = ScriptedExecutor::default();
    let mut observer = RecordingObserver::default();
    let mut drafts = RecordingDrafts::default();
    let mut ids = ScriptedIds {
        values: VecDeque::new(),
    };
    let abort = CountingAbort {
        calls: Cell::new(0),
        reason: AbortReason::Cancelled,
    };
    let clock = FixedClock;
    let runner = AgentRunner::new(
        &[],
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut drafts,
        &mut ids,
        &abort,
        &clock,
    );

    let result = block_on(runner.run(&invocation)).unwrap();

    assert_eq!(result.stop_reason, Some(RunStopReason::MaxModelCalls));
    assert_eq!(result.steps, [StepName::FinishRun]);
    assert_eq!(abort.calls.get(), 0);
    assert!(gateway.inputs.is_empty());
}

#[test]
fn an_explicit_grant_is_not_blocked_by_an_ungranted_name_collision() {
    let mut invocation = invocation();
    invocation
        .allowed_capabilities
        .push("one.lookup".parse().unwrap());
    let mut first = capability(json!({"type": "object"}), None);
    first.id = "one.lookup".parse().unwrap();
    let mut second = first.clone();
    second.id = "two.lookup".parse().unwrap();
    let script = vec![model_turn(json!({"content": "done"}))];

    let run = scripted_run(
        &invocation,
        &[first, second],
        script,
        HashMap::new(),
        vec!["model-1"],
    );

    assert_eq!(
        run.result.unwrap().stop_reason,
        Some(RunStopReason::Finished)
    );
    assert_eq!(run.gateway.inputs.len(), 1);
}

#[test]
fn pending_tool_batch_finishes_after_the_last_model_call() {
    let mut invocation = invocation();
    invocation.max_model_calls = 1;
    invocation
        .allowed_capabilities
        .push("test.lookup".parse().unwrap());
    let capability = capability(json!({"type": "object"}), None);
    let script = vec![model_turn(json!({
        "tool_calls": [
            tool_call("call-1", "lookup", "{}"),
            tool_call("call-2", "lookup", "{}"),
        ],
    }))];
    let mut tool_results = HashMap::new();
    tool_results.insert(
        "test.lookup".to_owned(),
        VecDeque::from([
            json!({"ok": true}).as_object().unwrap().clone(),
            json!({"ok": true}).as_object().unwrap().clone(),
        ]),
    );

    let run = scripted_run(
        &invocation,
        &[capability],
        script,
        tool_results,
        vec!["model-1", "result-1", "result-2"],
    );
    let result = run.result.unwrap();

    assert_eq!(result.stop_reason, Some(RunStopReason::MaxModelCalls));
    assert_eq!(run.gateway.inputs.len(), 1);
    assert_eq!(run.executor.calls.len(), 2);
    assert_eq!(result.events.len(), 5);
    assert!(run.ids.values.is_empty());
}

#[test]
fn stopping_tool_suppresses_later_calls_in_the_same_batch() {
    let mut invocation = invocation();
    invocation.max_model_calls = 1;
    invocation
        .allowed_capabilities
        .push("test.stop_now".parse().unwrap());
    invocation
        .allowed_capabilities
        .push("test.lookup".parse().unwrap());
    let mut stop_cap = capability(json!({"type": "object"}), None);
    stop_cap.id = "test.stop_now".parse().unwrap();
    let lookup_cap = capability(json!({"type": "object"}), None);
    let script = vec![model_turn(json!({
        "tool_calls": [
            tool_call("call-stop", "stop_now", "{}"),
            tool_call("call-lookup", "lookup", "{}"),
        ],
    }))];
    let mut tool_results = HashMap::new();
    tool_results.insert(
        "test.stop_now".to_owned(),
        VecDeque::from([json!({"ok": true, "stop": true})
            .as_object()
            .unwrap()
            .clone()]),
    );

    let run = scripted_run(
        &invocation,
        &[stop_cap, lookup_cap],
        script,
        tool_results,
        vec!["model-1", "result-1"],
    );
    let result = run.result.unwrap();

    assert_eq!(result.stop_reason, Some(RunStopReason::ToolStop));
    assert_eq!(run.executor.calls.len(), 1);
    assert_eq!(
        run.executor.calls[0].capability_id.as_str(),
        "test.stop_now"
    );
    assert_eq!(result.events.len(), 3);
    assert!(run.ids.values.is_empty());
}

#[test]
fn model_telemetry_is_attached_only_to_the_first_result_in_a_batch() {
    let mut invocation = invocation();
    invocation.max_model_calls = 1;
    invocation
        .allowed_capabilities
        .push("test.lookup".parse().unwrap());
    let capability = capability(json!({"type": "object"}), None);
    let mut turn = model_turn(json!({
        "tool_calls": [
            tool_call("call-1", "lookup", "{}"),
            tool_call("call-2", "lookup", "{}"),
        ],
    }));
    turn.telemetry = json!({"request_id": "request-1"})
        .as_object()
        .unwrap()
        .clone();
    let mut tool_results = HashMap::new();
    tool_results.insert(
        "test.lookup".to_owned(),
        VecDeque::from([
            json!({"ok": true}).as_object().unwrap().clone(),
            json!({"ok": true}).as_object().unwrap().clone(),
        ]),
    );

    let run = scripted_run(
        &invocation,
        &[capability],
        vec![turn],
        tool_results,
        vec!["model-1", "result-1", "result-2"],
    );
    let result = run.result.unwrap();
    let mut tool_results = Vec::new();
    for event in &result.events {
        if event.payload.get("_timeline_type") == Some(&json!("tool_result")) {
            tool_results.push(event);
        }
    }

    assert_eq!(tool_results.len(), 2);
    assert_eq!(
        tool_results[0].payload.get("model_telemetry"),
        Some(&json!({"request_id": "request-1"}))
    );
    assert_eq!(tool_results[1].payload.get("model_telemetry"), None);
}

#[test]
fn effect_scope_falls_back_to_source_queue_item_id() {
    let mut invocation = invocation();
    invocation.max_model_calls = 1;
    invocation.effect_scope = None;
    invocation.source_queue_item_id = Some("qi_fallback_1".to_owned());
    invocation
        .allowed_capabilities
        .push("ansi.bash".parse().unwrap());
    let mut bash = capability(
        json!({"type": "object"}),
        Some(DeliverySemantics::UnsafeToRetry),
    );
    bash.id = "ansi.bash".parse().unwrap();
    let script = vec![model_turn(json!({
        "tool_calls": [tool_call("call-bash", "bash", "{\"command\":\"echo hi\"}")],
    }))];
    let mut tool_results = HashMap::new();
    tool_results.insert(
        "ansi.bash".to_owned(),
        VecDeque::from([json!({"ok": true}).as_object().unwrap().clone()]),
    );

    let run = scripted_run(
        &invocation,
        &[bash],
        script,
        tool_results,
        vec!["model-1", "result-1"],
    );
    let result = run.result.unwrap();
    let planned = result
        .events
        .iter()
        .find(|event| event.event_type == "runtime.effect.planned")
        .expect("planned effect event");
    assert_eq!(planned.payload["scope"], json!("qi_fallback_1"));
    assert_eq!(planned.payload["queue_item_id"], json!("qi_fallback_1"));
}

#[test]
fn invalid_tool_calls_become_stable_results_without_execution() {
    let mut invocation = invocation();
    invocation.max_model_calls = 1;
    invocation
        .allowed_capabilities
        .push("test.lookup".parse().unwrap());
    let capability = capability(
        json!({
            "type": "object",
            "required": ["limit"],
            "properties": {"limit": {"type": "integer", "minimum": 1}},
            "additionalProperties": false,
        }),
        None,
    );
    let script = vec![model_turn(json!({
        "tool_calls": [
            tool_call("call-json", "lookup", "{"),
            tool_call("call-schema", "lookup", "{\"limit\":0}"),
            tool_call("call-unknown", "missing", "{}"),
            {"id": "call-shape", "type": "function"},
        ],
    }))];

    let run = scripted_run(
        &invocation,
        &[capability],
        script,
        HashMap::new(),
        vec![
            "model-1",
            "result-json",
            "result-schema",
            "result-unknown",
            "result-shape",
        ],
    );
    let result = run.result.unwrap();
    let mut error_codes = Vec::new();
    let mut statuses = Vec::new();
    for event in &result.events {
        if event.event_type != "ansi.tool_call.failed" {
            continue;
        }
        let code = event
            .payload
            .get("result")
            .and_then(Value::as_object)
            .and_then(|result| result.get("error"))
            .and_then(Value::as_object)
            .and_then(|error| error.get("code"))
            .and_then(Value::as_str)
            .unwrap();
        error_codes.push(code.to_owned());
        statuses.push(
            event
                .payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap()
                .to_owned(),
        );
    }

    assert_eq!(
        error_codes,
        [
            "invalid-json-args",
            "invalid-tool-args",
            "unknown-tool",
            "invalid-tool-call",
        ]
    );
    assert_eq!(statuses, ["refused", "failed", "refused", "refused"]);
    assert!(run.executor.calls.is_empty());
    let shape_call = &result.events[result.events.len() - 2].payload;
    assert!(!shape_call.contains_key("status"));
    assert!(!shape_call.contains_key("arguments"));
}

#[test]
fn effect_lifecycle_is_recorded_around_execution() {
    let mut invocation = invocation();
    invocation.max_model_calls = 1;
    invocation.effect_scope = Some("attempt-7".to_owned());
    invocation
        .allowed_capabilities
        .push("test.lookup".parse().unwrap());
    let capability = capability(
        json!({"type": "object"}),
        Some(DeliverySemantics::IdempotentWithKey),
    );
    let script = vec![model_turn(json!({
        "tool_calls": [tool_call("call-1", "lookup", "{}")],
    }))];
    let mut tool_results = HashMap::new();
    tool_results.insert(
        "test.lookup".to_owned(),
        VecDeque::from([json!({"ok": true}).as_object().unwrap().clone()]),
    );

    let run = scripted_run(
        &invocation,
        &[capability],
        script,
        tool_results,
        vec!["model-1", "result-1"],
    );
    let result = run.result.unwrap();
    let mut statuses = Vec::new();
    for event in &result.events {
        let Some(status) = event.event_type.strip_prefix("runtime.effect.") else {
            continue;
        };
        statuses.push(status);
    }
    assert_eq!(statuses, ["planned", "started", "completed"]);
    let effect_key = run.executor.calls[0].effect_key.as_deref().unwrap();
    assert!(effect_key.starts_with("effect:b3:"));
    for event in &result.events {
        if !event.event_type.starts_with("runtime.effect.") {
            continue;
        }
        assert_eq!(event.payload["effect_key"], effect_key);
        assert_eq!(event.payload["semantics"], "idempotent_with_key");
        assert_eq!(event.payload["scope"], "attempt-7");
        assert_eq!(event.caused_by.as_deref(), Some("call-1"));
    }
}

#[test]
fn recorder_failure_stops_before_an_effect_crosses_its_barrier() {
    let mut invocation = invocation();
    invocation.max_model_calls = 1;
    invocation.effect_scope = Some("attempt-7".to_owned());
    invocation
        .allowed_capabilities
        .push("test.lookup".parse().unwrap());
    let capability = capability(
        json!({"type": "object"}),
        Some(DeliverySemantics::IdempotentWithKey),
    );
    let capabilities = [capability];
    let mut gateway = ScriptedGateway {
        script: VecDeque::from([model_turn(json!({
            "tool_calls": [tool_call("call-1", "lookup", "{}")],
        }))]),
        inputs: Vec::new(),
        cancellation: None,
    };
    let mut executor = ScriptedExecutor::default();
    let mut observer = RecordingObserver::default();
    let mut drafts = RejectingDrafts {
        event_type: "runtime.effect.started",
    };
    let mut ids = ScriptedIds {
        values: VecDeque::from(["model-1".to_owned()]),
    };
    let abort = FixedAbort { reason: None };
    let clock = FixedClock;
    let runner = AgentRunner::new(
        &capabilities,
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut drafts,
        &mut ids,
        &abort,
        &clock,
    );

    let error = block_on(runner.run(&invocation)).unwrap_err();

    let AgentRunError::Failed(error) = error else {
        panic!("draft rejection must fail the run")
    };
    assert_eq!(error.kind, AgentErrorKind::Durability);
    assert!(executor.calls.is_empty());
}

#[test]
fn cancellation_during_an_unsafe_tool_records_ambiguity_before_aborting() {
    let mut invocation = invocation();
    invocation.max_model_calls = 2;
    invocation.effect_scope = Some("attempt-7".to_owned());
    invocation
        .allowed_capabilities
        .push("test.lookup".parse().unwrap());
    let capabilities = [capability(
        json!({"type": "object"}),
        Some(DeliverySemantics::UnsafeToRetry),
    )];
    let reason = Rc::new(Cell::new(None));
    let mut gateway = ScriptedGateway {
        script: VecDeque::from([
            model_turn(json!({
                "tool_calls": [tool_call("call-1", "lookup", "{}")],
            })),
            model_turn(json!({"content": "must not run"})),
        ]),
        inputs: Vec::new(),
        cancellation: None,
    };
    let mut executor = AbortReturningExecutor {
        trigger: Some(Rc::clone(&reason)),
        observed: None,
    };
    let mut observer = RecordingObserver::default();
    let mut drafts = RecordingDrafts::default();
    let mut ids = ScriptedIds {
        values: VecDeque::from(["model-1".to_owned(), "result-1".to_owned()]),
    };
    let abort = SharedAbort { reason };
    let clock = FixedClock;
    let runner = AgentRunner::new(
        &capabilities,
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut drafts,
        &mut ids,
        &abort,
        &clock,
    );

    let aborted = match block_on(runner.run(&invocation)) {
        Err(AgentRunError::Aborted(aborted)) => aborted,
        Err(AgentRunError::Failed(error)) => panic!("unexpected failure: {error}"),
        Ok(result) => panic!("unexpected successful result: {result:?}"),
    };

    assert_eq!(executor.observed, Some(AbortReason::Cancelled));
    assert_eq!(gateway.inputs.len(), 1);
    assert!(ids.values.is_empty());
    assert_eq!(aborted.reason, AbortReason::Cancelled);
    assert_eq!(
        aborted
            .result
            .events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>(),
        [
            "ansi.model_call.completed",
            "ansi.tool_call.started",
            "runtime.effect.planned",
            "runtime.effect.started",
            "ansi.tool_call.failed",
            "runtime.effect.ambiguous",
            "ansi.turn.failed",
        ]
    );
    assert_eq!(
        aborted.result.events[4].payload["result"]["error"]["code"],
        "tool-aborted"
    );
    assert_eq!(
        aborted.result.events.last().unwrap().caused_by.as_deref(),
        Some("result-1")
    );
}

#[test]
fn deadline_during_a_retry_safe_tool_records_failure_before_aborting() {
    let mut invocation = invocation();
    invocation.max_model_calls = 2;
    invocation.deadline_ms = Some(100);
    invocation.effect_scope = Some("attempt-8".to_owned());
    invocation
        .allowed_capabilities
        .push("test.lookup".parse().unwrap());
    let capabilities = [capability(
        json!({"type": "object"}),
        Some(DeliverySemantics::IdempotentWithKey),
    )];
    let mut gateway = ScriptedGateway {
        script: VecDeque::from([
            model_turn(json!({
                "tool_calls": [tool_call("call-1", "lookup", "{}")],
            })),
            model_turn(json!({"content": "must not run"})),
        ]),
        inputs: Vec::new(),
        cancellation: None,
    };
    let mut executor = AbortReturningExecutor {
        trigger: None,
        observed: None,
    };
    let mut observer = RecordingObserver::default();
    let mut drafts = RecordingDrafts::default();
    let mut ids = ScriptedIds {
        values: VecDeque::from(["model-1".to_owned(), "result-1".to_owned()]),
    };
    let abort = FixedAbort { reason: None };
    let clock = ToolDeadlineClock {
        calls: Cell::new(0),
    };
    let runner = AgentRunner::new(
        &capabilities,
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut drafts,
        &mut ids,
        &abort,
        &clock,
    );

    let aborted = match block_on(runner.run(&invocation)) {
        Err(AgentRunError::Aborted(aborted)) => aborted,
        Err(AgentRunError::Failed(error)) => panic!("unexpected failure: {error}"),
        Ok(result) => panic!("unexpected successful result: {result:?}"),
    };

    assert_eq!(executor.observed, Some(AbortReason::DeadlineExceeded));
    assert_eq!(gateway.inputs.len(), 1);
    assert!(ids.values.is_empty());
    assert_eq!(aborted.reason, AbortReason::DeadlineExceeded);
    assert_eq!(
        aborted
            .result
            .events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>(),
        [
            "ansi.model_call.completed",
            "ansi.tool_call.started",
            "runtime.effect.planned",
            "runtime.effect.started",
            "ansi.tool_call.failed",
            "runtime.effect.failed",
            "ansi.turn.failed",
        ]
    );
}

#[test]
fn empty_generated_event_ids_fail_the_invocation() {
    let invocation = invocation();
    let script = vec![model_turn(json!({"content": "done"}))];
    let run = scripted_run(&invocation, &[], script, HashMap::new(), vec![""]);

    let error = match run.result {
        Err(AgentRunError::Failed(error)) => error,
        Err(AgentRunError::Aborted(aborted)) => {
            panic!("unexpected abort: {}", aborted.reason)
        }
        Ok(result) => panic!("unexpected successful result: {result:?}"),
    };
    assert_eq!(error.kind, AgentErrorKind::Identity);
    assert_eq!(error.message, "event id must not be empty");
}

#[test]
fn a_deadline_that_expires_during_model_work_aborts_the_run() {
    let mut invocation = invocation();
    invocation.deadline_ms = Some(100);
    let mut gateway = AbortAwareGateway::default();
    let mut executor = ScriptedExecutor::default();
    let mut observer = RecordingObserver::default();
    let mut drafts = RecordingDrafts::default();
    let mut ids = ScriptedIds {
        values: VecDeque::new(),
    };
    let abort = FixedAbort { reason: None };
    let clock = CrossingDeadlineClock {
        calls: Cell::new(0),
    };
    let runner = AgentRunner::new(
        &[],
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut drafts,
        &mut ids,
        &abort,
        &clock,
    );

    let aborted = match block_on(runner.run(&invocation)) {
        Err(AgentRunError::Aborted(aborted)) => aborted,
        Err(AgentRunError::Failed(error)) => panic!("unexpected failure: {error}"),
        Ok(result) => panic!("unexpected successful result: {result:?}"),
    };
    assert_eq!(gateway.observed, Some(AbortReason::DeadlineExceeded));
    assert_eq!(aborted.reason, AbortReason::DeadlineExceeded);
    assert_eq!(aborted.result.events.len(), 1);
}

#[test]
fn successful_model_response_survives_a_newly_crossed_deadline() {
    let mut invocation = invocation();
    invocation.deadline_ms = Some(100);
    let mut gateway = SuccessfulDeadlineCrossingGateway::default();
    let mut executor = ScriptedExecutor::default();
    let mut observer = RecordingObserver::default();
    let mut drafts = RecordingDrafts::default();
    let mut ids = ScriptedIds {
        values: VecDeque::from(["model-1".to_owned()]),
    };
    let abort = FixedAbort { reason: None };
    let clock = CrossingDeadlineClock {
        calls: Cell::new(0),
    };
    let runner = AgentRunner::new(
        &[],
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut drafts,
        &mut ids,
        &abort,
        &clock,
    );

    let result = block_on(runner.run(&invocation)).unwrap();

    assert_eq!(gateway.observed, Some(AbortReason::DeadlineExceeded));
    assert_eq!(result.stop_reason, Some(RunStopReason::Finished));
    assert_eq!(result.final_answer, "done");
    assert_eq!(
        result
            .events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>(),
        ["ansi.model_call.completed"]
    );
    assert_eq!(clock.calls.get(), 2);
}

#[derive(Default)]
struct JournalBackedDrafts {
    journal: ansi_journal::MemoryJournal,
    next_timestamp_ms: i64,
}

impl DraftRecorder for JournalBackedDrafts {
    fn record(
        &mut self,
        event_id: &str,
        draft: &ansi_journal::DraftEvent,
    ) -> Result<String, ansi_agent::AgentError> {
        self.next_timestamp_ms += 1;
        let event = ansi_journal::Event {
            id: event_id.to_owned(),
            event_type: draft.event_type.clone(),
            source: draft.source.clone(),
            payload: draft.payload.clone(),
            idempotency_key: draft.idempotency_key.clone(),
            caused_by: draft.caused_by.clone(),
            session_id: draft.session_id.clone(),
            run_id: draft.run_id.clone(),
            turn_id: draft.turn_id.clone(),
            timestamp_ms: self.next_timestamp_ms,
            cursor: None,
        };
        let outcome = self
            .journal
            .append(event)
            .map_err(|error| ansi_agent::AgentError::durability(error.to_string()))?;
        Ok(outcome.event.id)
    }
}

#[test]
fn repeated_identical_tool_calls_in_one_turn_get_distinct_effect_keys() {
    let mut invocation = invocation();
    invocation.max_model_calls = 4;
    invocation.effect_scope = Some("qi_repeat_1".to_owned());
    invocation
        .allowed_capabilities
        .push("test.lookup".parse().unwrap());
    let capabilities = [capability(
        json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
            "required": ["command"],
            "additionalProperties": false
        }),
        Some(DeliverySemantics::UnsafeToRetry),
    )];
    let mut gateway = ScriptedGateway {
        script: VecDeque::from([
            model_turn(json!({
                "tool_calls": [tool_call("call-1", "lookup", "{\"command\":\"cargo test\"}")],
            })),
            model_turn(json!({
                "tool_calls": [tool_call("call-2", "lookup", "{\"command\":\"cargo test\"}")],
            })),
            model_turn(json!({
                "tool_calls": [tool_call("call-3", "lookup", "{\"command\":\"cargo test\"}")],
            })),
            model_turn(json!({"content": "all green"})),
        ]),
        inputs: Vec::new(),
        cancellation: None,
    };
    let mut results = HashMap::new();
    results.insert(
        "test.lookup".to_owned(),
        VecDeque::from([
            json!({"ok": false, "content": [{"type": "text", "text": "1 failed"}]})
                .as_object()
                .unwrap()
                .clone(),
            json!({"ok": true, "content": [{"type": "text", "text": "passed (1.2s)"}]})
                .as_object()
                .unwrap()
                .clone(),
            json!({"ok": true, "content": [{"type": "text", "text": "passed (0.9s)"}]})
                .as_object()
                .unwrap()
                .clone(),
        ]),
    );
    let mut executor = ScriptedExecutor {
        results,
        ..ScriptedExecutor::default()
    };
    let mut observer = RecordingObserver::default();
    let mut drafts = JournalBackedDrafts::default();
    let mut ids = ScriptedIds {
        values: VecDeque::from([
            "model-1".to_owned(),
            "result-1".to_owned(),
            "model-2".to_owned(),
            "result-2".to_owned(),
            "model-3".to_owned(),
            "result-3".to_owned(),
            "model-4".to_owned(),
        ]),
    };
    let abort = FixedAbort { reason: None };
    let clock = FixedClock;
    let runner = AgentRunner::new(
        &capabilities,
        &mut gateway,
        &mut executor,
        &mut observer,
        &mut drafts,
        &mut ids,
        &abort,
        &clock,
    );

    let result = block_on(runner.run(&invocation)).unwrap();

    assert_eq!(result.stop_reason, Some(RunStopReason::Finished));
    assert_eq!(result.final_answer, "all green");
    assert_eq!(executor.calls.len(), 3);
    let keys: Vec<&str> = executor
        .calls
        .iter()
        .map(|call| call.effect_key.as_deref().unwrap())
        .collect();
    assert!(keys.iter().all(|key| key.starts_with("effect:b3:")));
    assert_ne!(keys[0], keys[1]);
    assert_ne!(keys[1], keys[2]);
    assert_ne!(keys[0], keys[2]);

    let effect_events: Vec<&ansi_journal::Event> = drafts
        .journal
        .entries()
        .iter()
        .map(|entry| &entry.event)
        .filter(|event| event.event_type.starts_with("runtime.effect."))
        .collect();
    assert_eq!(effect_events.len(), 9);
    let statuses: Vec<&str> = effect_events
        .iter()
        .map(|event| event.event_type.strip_prefix("runtime.effect.").unwrap())
        .collect();
    assert_eq!(
        statuses,
        [
            "planned",
            "started",
            "ambiguous",
            "planned",
            "started",
            "completed",
            "planned",
            "started",
            "completed",
        ]
    );
    let (chunks, remainder) = effect_events.as_chunks::<3>();
    assert!(remainder.is_empty());
    for (idx, chunk) in chunks.iter().enumerate() {
        let expected_cause = format!("call-{}", idx + 1);
        for event in chunk {
            assert_eq!(event.payload["effect_key"], keys[idx]);
            assert_eq!(event.payload["scope"], "qi_repeat_1");
            assert_eq!(event.payload["queue_item_id"], "qi_repeat_1");
            assert_eq!(event.caused_by.as_deref(), Some(expected_cause.as_str()));
        }
    }
}
