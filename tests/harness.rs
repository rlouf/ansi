use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{Read as IoRead, Write as IoWrite};
use std::net::{TcpListener, TcpStream};
use std::process::{Command as ProcessCommand, ExitCode};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use harness::actions::{Action, Edit, Finish, FinishStatus, Read, RunTests};
use harness::compiler::{
    ConstraintCompiler, ConstraintMode, TestingConstraint, TestingConstraintCompiler,
    UnconstrainedCompiler,
};
use harness::context::{
    ContextConfig, ModelContext, ObservationFormat, WorkspaceView, project_context,
};
use harness::contract::{
    ActionSpaceRefinement, ToolRule, build_action_contract, resolve_refinement,
};
use harness::harness::{
    ActionOutcome, ActionSelection, AgentHarness, AgentPolicy, EpisodeSpec, HarnessError,
    InheritAllPolicy, PolicyError, PolicyEvent, PolicyIdentity, PolicyPlan, PolicyStage,
    PolicyTransitionTrace, PolicyTurn, StepOutcome, TraceEntry, TraceOutcome, replay_policy_plan,
    replay_policy_update,
};
use harness::knowledge::{KnowledgeState, reduce_knowledge};
use harness::model::{
    ActionPresentation, ActionSurfaceProfile, BearerToken, Model, ModelConfigError, ModelEmission,
    ModelError, ModelGeneration, ModelOutput, ModelProfile, ModelTiming, ModelUsage,
    OpenAiChatCompletionsConfig, OpenAiChatCompletionsModel, ProfileIdentity, ScriptedModel,
    SurfaceCall,
};
use harness::observations::Observation;
use harness::types::Revision;
use harness::workspace::{InMemoryWorkspace, Workspace};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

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
        emission: ModelEmission::Text {
            presentation,
            text: text.into(),
        },
        usage,
        timing: None,
    }
}

#[derive(Debug)]
struct RecordedHttpRequest {
    request_line: String,
    headers: BTreeMap<String, String>,
    body: String,
}

struct FakeHttpServer {
    endpoint: String,
    request: Receiver<RecordedHttpRequest>,
    thread: Option<JoinHandle<()>>,
}

struct FakeHttpSequenceServer {
    endpoint: String,
    requests: Receiver<RecordedHttpRequest>,
    thread: Option<JoinHandle<()>>,
}

impl FakeHttpSequenceServer {
    fn new(bodies: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .expect("the sequence endpoint should bind an ephemeral local port");
        let address = listener
            .local_addr()
            .expect("the sequence endpoint should expose its local address");
        let endpoint = format!("http://{address}/v1");
        let (sender, requests) = mpsc::channel();
        let thread = thread::spawn(move || {
            for body in bodies {
                let (mut stream, _address) = listener
                    .accept()
                    .expect("the adapter should make every scripted request");
                sender
                    .send(read_http_request(&mut stream))
                    .expect("the test should retain its sequence request receiver");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("the sequence endpoint should return its complete response");
            }
        });
        Self {
            endpoint,
            requests,
            thread: Some(thread),
        }
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn take_requests(mut self, count: usize) -> Vec<RecordedHttpRequest> {
        let mut requests = Vec::new();
        for _index in 0..count {
            requests.push(
                self.requests
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the adapter should send every scripted request"),
            );
        }
        self.thread
            .take()
            .expect("the sequence thread should be present")
            .join()
            .expect("the sequence endpoint should finish cleanly");
        requests
    }
}

impl FakeHttpServer {
    fn new(status: &str, headers: Vec<(&str, &str)>, body: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .expect("the fake endpoint should bind an ephemeral local port");
        let address = listener
            .local_addr()
            .expect("the fake endpoint should expose its local address");
        let endpoint = format!("http://{address}/v1");
        let status = String::from(status);
        let mut owned_headers = Vec::new();
        for (name, value) in headers {
            owned_headers.push((String::from(name), String::from(value)));
        }
        let body = String::from(body);
        let (sender, request) = mpsc::channel();
        let thread = thread::spawn(move || {
            let (mut stream, _address) = listener
                .accept()
                .expect("the adapter should connect to the fake endpoint");
            let request = read_http_request(&mut stream);
            sender
                .send(request)
                .expect("the test should retain its request receiver");
            let mut response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (name, value) in owned_headers {
                response.push_str(&name);
                response.push_str(": ");
                response.push_str(&value);
                response.push_str("\r\n");
            }
            response.push_str("\r\n");
            response.push_str(&body);
            stream
                .write_all(response.as_bytes())
                .expect("the fake endpoint should return its complete response");
        });
        Self {
            endpoint,
            request,
            thread: Some(thread),
        }
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn take_request(&mut self) -> RecordedHttpRequest {
        let request = self
            .request
            .recv_timeout(Duration::from_secs(5))
            .expect("the adapter should send one request");
        let Some(thread) = self.thread.take() else {
            panic!("the fake request should be consumed only once")
        };
        thread
            .join()
            .expect("the fake endpoint thread should finish cleanly");
        request
    }
}

fn read_http_request(stream: &mut TcpStream) -> RecordedHttpRequest {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("the fake connection should accept a read timeout");
    let mut bytes = Vec::new();
    let mut content_length = None;
    loop {
        let mut chunk = [0_u8; 4096];
        let read = stream
            .read(&mut chunk)
            .expect("the adapter request should be readable");
        assert!(
            read > 0,
            "the adapter closed before sending its full request"
        );
        bytes.extend_from_slice(&chunk[..read]);
        if content_length.is_none() {
            let Some(header_end) = find_header_end(&bytes) else {
                continue;
            };
            let header = String::from_utf8(bytes[..header_end].to_vec())
                .expect("HTTP request headers should be UTF-8");
            content_length = Some(parse_content_length(&header));
        }
        let Some(header_end) = find_header_end(&bytes) else {
            continue;
        };
        let Some(content_length) = content_length else {
            continue;
        };
        if bytes.len() >= header_end + 4 + content_length {
            break;
        }
    }

    let header_end = find_header_end(&bytes).expect("the request should contain HTTP headers");
    let header = String::from_utf8(bytes[..header_end].to_vec())
        .expect("HTTP request headers should be UTF-8");
    let body = String::from_utf8(bytes[header_end + 4..].to_vec())
        .expect("the JSON request body should be UTF-8");
    let mut lines = header.split("\r\n");
    let request_line = lines
        .next()
        .expect("the request should contain a request line")
        .to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            panic!("each HTTP header should contain a colon")
        };
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    RecordedHttpRequest {
        request_line,
        headers,
        body,
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 4 {
        return None;
    }
    for index in 0..=bytes.len() - 4 {
        if bytes[index..index + 4] == *b"\r\n\r\n" {
            return Some(index);
        }
    }
    None
}

fn parse_content_length(header: &str) -> usize {
    for line in header.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            return value
                .trim()
                .parse()
                .expect("the adapter should send a numeric content length");
        }
    }
    panic!("the adapter should send content-length")
}

fn harness_command() -> ProcessCommand {
    ProcessCommand::new(env!("CARGO_BIN_EXE_harness"))
}

fn function_call_response(name: &str, arguments: &str) -> String {
    serde_json::json!({
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_cli",
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": arguments
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
    .to_string()
}

fn assistant_text_response(content: &str) -> String {
    serde_json::json!({
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content
            },
            "finish_reason": "stop"
        }]
    })
    .to_string()
}

fn compiled_openai_turn(
    workspace: &mut InMemoryWorkspace,
    task: &str,
) -> (ModelContext, harness::compiler::UnconstrainedConstraint) {
    let observed = workspace
        .observe()
        .expect("the in-memory workspace should provide ambient state");
    let knowledge = reduce_knowledge(KnowledgeState::default(), observed);
    let context = project_context(task, &knowledge, &[], &ContextConfig::default());
    let semantic = build_action_contract(&knowledge);
    let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
        .expect("inherit-all should preserve the semantic contract")
        .effective;
    let mut compiler = UnconstrainedCompiler::new();
    let constraint = compiler
        .compile(
            &profile("generic-tools", ActionSurfaceProfile::StructuredJson),
            &contract,
        )
        .expect("the unconstrained surface should compile");
    (context, constraint)
}

fn openai_result_for_response(
    body: &str,
    response_body_limit: u64,
) -> Result<ModelGeneration, ModelError> {
    let mut server = FakeHttpServer::new("200 OK", Vec::new(), body);
    let config = OpenAiChatCompletionsConfig::new(server.endpoint(), "test-model")
        .expect("the fake endpoint configuration should be valid")
        .with_response_body_limit(response_body_limit);
    let mut model = OpenAiChatCompletionsModel::new(config);
    let mut workspace = InMemoryWorkspace::new(BTreeMap::new(), BTreeMap::new());
    let (context, constraint) = compiled_openai_turn(&mut workspace, "Do nothing.");
    let result = model.generate(&context, &constraint);
    server.take_request();
    result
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
        InheritAllPolicy::new(profile(
            "generic-tools",
            ActionSurfaceProfile::StructuredJson,
        )),
        EpisodeSpec::new("Fix the flaky retry test."),
    )
    .expect("the inherit-all policy should initialize");

    let finish = harness
        .run()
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
    let initial_read = compilations[0]
        .contract()
        .read
        .as_ref()
        .expect("the initial turn should allow reading");
    assert_eq!(initial_read.files.len(), 15);
    assert!(initial_read.files.contains(&source));
    assert!(compilations[0].contract().edit.is_none());
    assert!(
        !compilations[0]
            .contract()
            .finish
            .as_ref()
            .expect("the initial turn should allow evidence-safe completion")
            .statuses
            .contains(&FinishStatus::Fixed)
    );

    let edit_domain = compilations[1]
        .contract()
        .edit
        .as_ref()
        .expect("the read snapshot should enable editing")
        .files
        .get(&source)
        .expect("reading the current editable snapshot should enable edit");
    assert_eq!(edit_domain.revision, base_revision);
    assert_eq!(edit_domain.snapshot.content, original_source);

    assert!(compilations[2].contract().edit.is_none());
    assert_eq!(
        compilations[2]
            .contract()
            .run_tests
            .as_ref()
            .expect("the discovered test should remain runnable")
            .tests,
        vec![retry_test]
    );
    assert!(
        !compilations[2]
            .contract()
            .finish
            .as_ref()
            .expect("the turn should allow evidence-safe completion")
            .statuses
            .contains(&FinishStatus::Fixed)
    );
    assert!(
        compilations[3]
            .contract()
            .finish
            .as_ref()
            .expect("passing evidence should enable fixed completion")
            .statuses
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
            Some(profile(
                "generic-tools",
                ActionSurfaceProfile::StructuredJson,
            ))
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
        InheritAllPolicy::new(profile(
            "generic-tools",
            ActionSurfaceProfile::StructuredJson,
        )),
        EpisodeSpec::new("Inspect one file."),
    )
    .expect("the inherit-all policy should initialize");

    let first = harness.step().expect("the read step should execute");

    assert_eq!(first, StepOutcome::Continue);
    assert_eq!(harness.trace().len(), 1);
    assert_eq!(
        harness.trace()[0].constraint_mode,
        ConstraintMode::Unconstrained
    );
    assert_eq!(harness.model().contexts().len(), 1);
    assert_eq!(
        harness.trace()[0].context.as_ref(),
        Some(&harness.model().contexts()[0])
    );
    assert_eq!(
        harness.trace()[0].context_digest.as_deref(),
        Some(context_digest(&harness.model().contexts()[0]).as_str())
    );
    assert_eq!(
        harness.trace()[0].workspace_id_before.as_ref(),
        harness.knowledge().workspace_id.as_ref()
    );

    let second = harness.step().expect("the finish step should execute");

    assert_eq!(second, StepOutcome::Finished(finish));
    assert_eq!(harness.trace().len(), 2);
    assert_eq!(
        harness.trace()[1].constraint_mode,
        ConstraintMode::Unconstrained
    );
    assert_eq!(harness.model().contexts().len(), 2);
    assert_eq!(
        harness.trace()[1].context.as_ref(),
        Some(&harness.model().contexts()[1])
    );
    assert_eq!(
        harness.trace()[1].context_digest.as_deref(),
        Some(context_digest(&harness.model().contexts()[1]).as_str())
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
        InheritAllPolicy::new(contextual_profile(top_level_config.clone())),
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the inherit-all policy should initialize");
    let mut none = AgentHarness::new(
        no_workspace,
        ScriptedModel::new(actions.clone()),
        TestingConstraintCompiler::new(),
        InheritAllPolicy::new(contextual_profile(no_workspace_config.clone())),
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the inherit-all policy should initialize");
    let mut full = AgentHarness::new(
        full_workspace,
        ScriptedModel::new(actions),
        TestingConstraintCompiler::new(),
        InheritAllPolicy::new(contextual_profile(full_workspace_config.clone())),
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the inherit-all policy should initialize");

    assert_eq!(top_level.run(), Ok(finish.clone()));
    assert_eq!(none.run(), Ok(finish.clone()));
    assert_eq!(full.run(), Ok(finish));

    assert_eq!(top_level.policy().profile().context(), &top_level_config);
    assert_eq!(none.policy().profile().context(), &no_workspace_config);
    assert_eq!(full.policy().profile().context(), &full_workspace_config);
    assert_eq!(
        top_level.trace()[0]
            .profile
            .as_ref()
            .expect("the successful turn should record its profile")
            .context(),
        &top_level_config
    );
    assert_eq!(
        none.trace()[0]
            .profile
            .as_ref()
            .expect("the successful turn should record its profile")
            .context(),
        &no_workspace_config
    );
    assert_eq!(
        full.trace()[0]
            .profile
            .as_ref()
            .expect("the successful turn should record its profile")
            .context(),
        &full_workspace_config
    );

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
        assert_eq!(entry.context.as_ref(), Some(context));
    }
    for (entry, context) in std::iter::zip(none.trace(), no_workspace_contexts) {
        assert_eq!(entry.context.as_ref(), Some(context));
    }
    for (entry, context) in std::iter::zip(full.trace(), full_workspace_contexts) {
        assert_eq!(entry.context.as_ref(), Some(context));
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
        InheritAllPolicy::new(selected_profile.clone()),
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the inherit-all policy should initialize");

    assert_eq!(harness.step(), Ok(StepOutcome::Continue));
    assert_eq!(harness.step(), Ok(StepOutcome::Finished(finish)));

    let contexts = harness.model().contexts();
    assert_eq!(contexts.len(), 2);
    assert!(!contexts[0].render().contains(source_content.trim()));
    assert!(contexts[1].render().contains(source_content.trim()));
    assert_eq!(harness.policy().profile().context(), &config);
    assert_eq!(harness.trace()[0].profile, Some(selected_profile.clone()));
    assert_eq!(harness.trace()[1].profile, Some(selected_profile));
    assert_eq!(harness.trace()[0].context.as_ref(), Some(&contexts[0]));
    assert_eq!(harness.trace()[1].context.as_ref(), Some(&contexts[1]));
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
        InheritAllPolicy::new(profile(
            "generic-shell",
            ActionSurfaceProfile::HybridTypedShell,
        )),
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the inherit-all policy should initialize");

    let result = harness
        .step()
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
        InheritAllPolicy::new(profile(
            "generic-tools",
            ActionSurfaceProfile::StructuredJson,
        )),
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the inherit-all policy should initialize");
    let mut hybrid = AgentHarness::new(
        hybrid_workspace,
        HybridScriptedModel::new(vec![hybrid_output.clone()]),
        TestingConstraintCompiler::new(),
        InheritAllPolicy::new(profile(
            "generic-shell",
            ActionSurfaceProfile::HybridTypedShell,
        )),
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the inherit-all policy should initialize");

    assert_eq!(structured.step(), Ok(StepOutcome::Continue));
    assert_eq!(hybrid.step(), Ok(StepOutcome::Continue));

    let (structured_raw, structured_action, structured_observation) =
        lowered_observation(&structured.trace()[0]);
    let (hybrid_raw, hybrid_action, hybrid_observation) = lowered_observation(&hybrid.trace()[0]);
    assert_eq!(structured_raw, &structured_output);
    assert_eq!(hybrid_raw, &hybrid_output);
    assert_ne!(structured_raw.emission, hybrid_raw.emission);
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
        InheritAllPolicy::new(profile(
            "generic-shell",
            ActionSurfaceProfile::HybridTypedShell,
        )),
        EpisodeSpec::new("Fix retry behavior through the typed shell surface."),
    )
    .expect("the inherit-all policy should initialize");

    let result = harness
        .run()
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
            .read
            .as_ref()
            .expect("the read action should remain visible")
            .labels
            .get(&source)
            .expect("the command resolver should receive the full file label")
            .as_str(),
        "src/retry.rs"
    );
    assert_eq!(
        harness.compiler().history()[2]
            .contract()
            .run_tests
            .as_ref()
            .expect("the test action should remain visible")
            .labels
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
            Some(profile(
                "generic-shell",
                ActionSurfaceProfile::HybridTypedShell,
            ))
        );
    }
}

#[test]
fn openai_adapter_sends_the_effective_native_tools_and_preserves_one_exact_call() {
    let response = serde_json::json!({
        "id": "chatcmpl_test",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_read_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"file\":\"src/retry.rs\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {
            "prompt_tokens": 31,
            "completion_tokens": 8,
            "total_tokens": 39
        },
        "compatible_extension": {"accepted": true}
    });
    let mut server = FakeHttpServer::new(
        "200 OK",
        vec![("x-request-id", "request_123")],
        &response.to_string(),
    );
    let token = BearerToken::new("local-secret").expect("the bearer token should be valid");
    let config = OpenAiChatCompletionsConfig::new(server.endpoint(), "test-model")
        .expect("the fake endpoint configuration should be valid")
        .with_system_prompt("Choose exactly one action.")
        .with_bearer_token(token);
    let mut model = OpenAiChatCompletionsModel::new(config);
    let mut workspace = InMemoryWorkspace::new(
        BTreeMap::from([(
            String::from("src/retry.rs"),
            String::from("pub fn retry() -> bool { false }\n"),
        )]),
        BTreeMap::new(),
    );
    let (context, constraint) = compiled_openai_turn(&mut workspace, "Inspect retry behavior.");

    let generation = model
        .generate(&context, &constraint)
        .expect("the compatible response should produce one surface call");

    let ModelGeneration::Output(output) = generation else {
        panic!("a provider adapter must return untrusted model output")
    };
    assert_eq!(
        output.emission,
        ModelEmission::Call(SurfaceCall {
            name: String::from("read"),
            arguments_json: String::from("{\"file\":\"src/retry.rs\"}"),
            call_id: Some(String::from("call_read_1")),
        })
    );
    assert_eq!(
        output.usage,
        Some(ModelUsage {
            input_tokens: 31,
            output_tokens: 8,
        })
    );
    let Some(ModelTiming { wall_time_millis }) = output.timing else {
        panic!("the adapter should measure request wall time")
    };
    assert!(wall_time_millis < 5_000);

    let request = server.take_request();
    assert_eq!(request.request_line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(
        request.headers.get("content-type").map(String::as_str),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer local-secret")
    );
    let body: serde_json::Value =
        serde_json::from_str(&request.body).expect("the request should contain valid JSON");
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["n"], 1);
    assert_eq!(body["stream"], false);
    assert_eq!(body["parallel_tool_calls"], false);
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][0]["content"], "Choose exactly one action.");
    assert_eq!(body["messages"][1]["role"], "user");
    assert_eq!(body["messages"][1]["content"], context.render());
    let tools = body["tools"]
        .as_array()
        .expect("the request should expose native function tools");
    let mut names = Vec::new();
    for tool in tools {
        names.push(
            tool["function"]["name"]
                .as_str()
                .expect("each tool should have a name"),
        );
        assert_eq!(tool["type"], "function");
    }
    assert_eq!(names, ["read", "search", "finish"]);
    assert_eq!(
        tools[0]["function"]["parameters"]["properties"]["file"]["type"],
        "string"
    );
    assert_eq!(
        tools[0]["function"]["parameters"]["properties"]["file"]["enum"],
        serde_json::json!(["src/retry.rs"])
    );
    assert_eq!(
        tools[1]["function"]["parameters"]["properties"]["query"]["minLength"],
        1
    );
    assert_eq!(
        tools[2]["function"]["parameters"]["properties"]["status"]["enum"],
        serde_json::json!(["no_change_required", "blocked"])
    );
}

#[test]
fn openai_configuration_rejects_invalid_values_and_redacts_tokens() {
    assert!(matches!(
        OpenAiChatCompletionsConfig::new("file:///tmp/socket", "model"),
        Err(ModelConfigError::InvalidBaseUrl { .. })
    ));
    assert_eq!(
        OpenAiChatCompletionsConfig::new("http://127.0.0.1:8080/v1", ""),
        Err(ModelConfigError::EmptyModel)
    );
    assert_eq!(
        BearerToken::new("bad\nheader"),
        Err(ModelConfigError::InvalidBearerToken)
    );
    let token = BearerToken::new("do-not-print-me").expect("the token should be valid");
    assert!(!format!("{token:?}").contains("do-not-print-me"));
}

#[test]
fn openai_adapter_rejects_hybrid_profiles_before_network_access() {
    let config = OpenAiChatCompletionsConfig::new("http://127.0.0.1:1/v1", "test-model")
        .expect("the unreachable HTTP base URL should still be syntactically valid");
    let mut model = OpenAiChatCompletionsModel::new(config);
    let knowledge = KnowledgeState::default();
    let context = project_context("Do nothing.", &knowledge, &[], &ContextConfig::default());
    let semantic = build_action_contract(&knowledge);
    let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
        .expect("inherit-all should preserve the semantic contract")
        .effective;
    let mut compiler = UnconstrainedCompiler::new();
    let constraint = compiler
        .compile(
            &profile("hybrid", ActionSurfaceProfile::HybridTypedShell),
            &contract,
        )
        .expect("the hybrid lowering surface itself should compile");
    assert_eq!(
        model.generate(&context, &constraint),
        Err(ModelError::UnsupportedActionSurface {
            surface: ActionSurfaceProfile::HybridTypedShell,
        })
    );
}

#[test]
fn openai_adapter_maps_http_errors_without_losing_request_identity() {
    let error_body = serde_json::json!({
        "error": {
            "message": "rate limit exceeded",
            "type": "rate_limit_error"
        }
    });
    let mut server = FakeHttpServer::new(
        "429 Too Many Requests",
        vec![("x-request-id", "request_rate_limited")],
        &error_body.to_string(),
    );
    let config = OpenAiChatCompletionsConfig::new(server.endpoint(), "test-model")
        .expect("the fake endpoint configuration should be valid");
    let mut model = OpenAiChatCompletionsModel::new(config);
    let mut workspace = InMemoryWorkspace::new(BTreeMap::new(), BTreeMap::new());
    let (context, constraint) = compiled_openai_turn(&mut workspace, "Do nothing.");

    let error = model
        .generate(&context, &constraint)
        .expect_err("the HTTP error must not become model output");

    assert_eq!(
        error,
        ModelError::HttpStatus {
            status: 429,
            request_id: Some(String::from("request_rate_limited")),
            message: String::from("rate limit exceeded"),
        }
    );
    server.take_request();
}

#[test]
fn openai_adapter_rejects_malformed_oversized_and_non_action_responses() {
    let malformed = openai_result_for_response("{", 1_024)
        .expect_err("malformed provider JSON should be rejected");
    assert!(matches!(malformed, ModelError::MalformedResponse { .. }));

    let oversized = openai_result_for_response(
        &serde_json::json!({"choices": [], "padding": "x".repeat(256)}).to_string(),
        32,
    )
    .expect_err("an oversized provider response should be rejected while reading");
    assert_eq!(oversized, ModelError::ResponseTooLarge { limit: 32 });

    let no_choice =
        openai_result_for_response(&serde_json::json!({"choices": []}).to_string(), 1_024)
            .expect_err("a response without a choice should be rejected");
    assert_eq!(
        no_choice,
        ModelError::InvalidResponse {
            message: String::from("expected one choice, received 0"),
        }
    );

    let mixed = serde_json::json!({
        "choices": [{
            "index": 0,
            "message": {
                "content": "I also changed the file.",
                "tool_calls": [{
                    "id": "call_mixed",
                    "type": "function",
                    "function": {"name": "finish", "arguments": "{}"}
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    let mixed = openai_result_for_response(&mixed.to_string(), 1_024)
        .expect_err("mixed prose and a function call should be rejected");
    assert_eq!(
        mixed,
        ModelError::InvalidResponse {
            message: String::from("response mixed a function call with assistant text or refusal"),
        }
    );

    let multiple_calls = serde_json::json!({
        "choices": [{
            "index": 0,
            "message": {
                "content": null,
                "tool_calls": [
                    {
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "search", "arguments": "{\"query\":\"a\"}"}
                    },
                    {
                        "id": "call_2",
                        "type": "function",
                        "function": {"name": "search", "arguments": "{\"query\":\"b\"}"}
                    }
                ]
            },
            "finish_reason": "tool_calls"
        }]
    });
    let multiple_calls = openai_result_for_response(&multiple_calls.to_string(), 2_048)
        .expect_err("multiple calls should violate one-action turn semantics");
    assert_eq!(
        multiple_calls,
        ModelError::InvalidResponse {
            message: String::from("expected one function call, received 2"),
        }
    );
}

#[test]
fn openai_adapter_reports_refused_connections_as_transport_failures() {
    let listener =
        TcpListener::bind("127.0.0.1:0").expect("the test should reserve an ephemeral local port");
    let address = listener
        .local_addr()
        .expect("the ephemeral listener should expose its address");
    drop(listener);
    let config = OpenAiChatCompletionsConfig::new(format!("http://{address}/v1"), "test-model")
        .expect("the now-unreachable URL should remain syntactically valid")
        .with_timeout(Duration::from_millis(100));
    let mut model = OpenAiChatCompletionsModel::new(config);
    let mut workspace = InMemoryWorkspace::new(BTreeMap::new(), BTreeMap::new());
    let (context, constraint) = compiled_openai_turn(&mut workspace, "Do nothing.");

    let error = model
        .generate(&context, &constraint)
        .expect_err("a refused connection should fail at the transport boundary");

    assert!(matches!(error, ModelError::Transport { .. }));
}

#[test]
fn openai_function_call_runs_through_harness_lowering_and_executor() {
    let response = serde_json::json!({
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_read_harness",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"file\":\"src/retry.rs\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    let mut server = FakeHttpServer::new("200 OK", Vec::new(), &response.to_string());
    let config = OpenAiChatCompletionsConfig::new(server.endpoint(), "test-model")
        .expect("the fake endpoint configuration should be valid");
    let model = OpenAiChatCompletionsModel::new(config);
    let workspace = InMemoryWorkspace::new(
        BTreeMap::from([(
            String::from("src/retry.rs"),
            String::from("pub fn retry() -> bool { false }\n"),
        )]),
        BTreeMap::new(),
    );
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the source should have an authoritative reference");
    let mut harness = AgentHarness::new(
        workspace,
        model,
        UnconstrainedCompiler::new(),
        InheritAllPolicy::new(profile(
            "generic-tools",
            ActionSurfaceProfile::StructuredJson,
        )),
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the inherit-all policy should initialize");

    assert_eq!(harness.step(), Ok(StepOutcome::Continue));

    let (output, action, observation) = lowered_observation(&harness.trace()[0]);
    assert_eq!(
        output.emission,
        ModelEmission::Call(SurfaceCall {
            name: String::from("read"),
            arguments_json: String::from("{\"file\":\"src/retry.rs\"}"),
            call_id: Some(String::from("call_read_harness")),
        })
    );
    assert_eq!(action, &Action::Read(Read::new(source)));
    let Observation::ReadResult(result) = observation else {
        panic!("the lowered read should return a typed read observation")
    };
    assert_eq!(result.snapshot.file, source);
    assert!(
        harness
            .knowledge()
            .file_snapshots
            .contains_key(&(source, result.snapshot.revision.clone()))
    );
    server.take_request();
}

#[test]
fn openai_call_cannot_mint_a_file_reference_from_a_plausible_path() {
    let response = serde_json::json!({
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_ghost",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"file\":\"src/plausible_but_missing.rs\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    let mut server = FakeHttpServer::new("200 OK", Vec::new(), &response.to_string());
    let config = OpenAiChatCompletionsConfig::new(server.endpoint(), "test-model")
        .expect("the fake endpoint configuration should be valid");
    let model = OpenAiChatCompletionsModel::new(config);
    let workspace = InMemoryWorkspace::new(
        BTreeMap::from([(
            String::from("src/retry.rs"),
            String::from("pub fn retry() -> bool { false }\n"),
        )]),
        BTreeMap::new(),
    );
    let mut harness = AgentHarness::new(
        workspace,
        model,
        UnconstrainedCompiler::new(),
        InheritAllPolicy::new(profile(
            "generic-tools",
            ActionSurfaceProfile::StructuredJson,
        )),
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the inherit-all policy should initialize");

    let error = harness
        .step()
        .expect_err("the unknown path should fail exact-turn lowering");

    let harness::harness::HarnessError::Lowering(harness::model::ModelSurfaceError::SurfaceCall {
        error,
    }) = error
    else {
        panic!("the valid provider response should fail only at surface lowering")
    };
    assert_eq!(
        error,
        harness::model::SurfaceCallError::UnknownFileLabel {
            label: String::from("src/plausible_but_missing.rs"),
        }
    );
    assert!(harness.knowledge().file_snapshots.is_empty());
    server.take_request();
}

#[test]
#[ignore = "requires a local OpenAI-compatible Qwen server"]
fn local_qwen_openai_adapter_smoke_test() {
    let base_url = std::env::var("HARNESS_OPENAI_BASE_URL")
        .unwrap_or_else(|_error| String::from("http://127.0.0.1:8080/v1"));
    let model_name = std::env::var("HARNESS_OPENAI_MODEL")
        .unwrap_or_else(|_error| String::from("mlx-community/Qwen3.8-27B-4bit"));
    let config = OpenAiChatCompletionsConfig::new(base_url, model_name)
        .expect("the local Qwen configuration should be valid");
    let model = OpenAiChatCompletionsModel::new(config);
    let workspace = InMemoryWorkspace::new(
        BTreeMap::from([(
            String::from("src/model.rs"),
            String::from("pub trait Model {}\n"),
        )]),
        BTreeMap::new(),
    );
    let source = workspace
        .file_ref("src/model.rs")
        .expect("the smoke workspace should expose src/model.rs");
    let mut harness = AgentHarness::new(
        workspace,
        model,
        UnconstrainedCompiler::new(),
        InheritAllPolicy::new(profile(
            "generic-tools",
            ActionSurfaceProfile::StructuredJson,
        )),
        EpisodeSpec::new("Call read for src/model.rs now."),
    )
    .expect("the inherit-all policy should initialize");

    assert_eq!(harness.step(), Ok(StepOutcome::Continue));

    let (output, action, observation) = lowered_observation(&harness.trace()[0]);
    let ModelEmission::Call(call) = &output.emission else {
        panic!("the local server should return one native function call")
    };
    assert_eq!(call.name, "read");
    assert_eq!(action, &Action::Read(Read::new(source)));
    let Observation::ReadResult(result) = observation else {
        panic!("the Qwen call should execute as a typed read")
    };
    assert_eq!(result.snapshot.file, source);
}

#[test]
fn cli_help_exposes_only_the_implemented_run_surface() {
    let output = harness_command()
        .arg("--help")
        .output()
        .expect("the harness binary should run");

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("help output should be UTF-8");
    assert!(stdout.contains("run"));
    assert!(!stdout.contains("--repo"));
    assert!(!stdout.contains("--profile"));
    assert!(!stdout.contains("--allow-edit"));
}

#[test]
fn linked_policy_factory_typechecks_against_cli_entry_point() {
    let entry_point = harness::run_cli::<InheritAllPolicy, fn(ModelProfile) -> InheritAllPolicy>;
    let _: fn(fn(ModelProfile) -> InheritAllPolicy) -> ExitCode = entry_point;
}

#[test]
fn cli_terminal_text_uses_native_conversation_and_six_tools() {
    let root = TempDir::new().expect("the CLI test should create a temporary repository");
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .expect("the CLI test should seed a repository file");
    let response = assistant_text_response("Nothing to change.");
    let mut server = FakeHttpServer::new("200 OK", Vec::new(), &response);

    let output = harness_command()
        .current_dir(root.path())
        .args([
            "run",
            "--task",
            "Inspect the repository and finish without a change.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .output()
        .expect("the harness CLI should call the fake model");

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).expect("CLI stdout should be UTF-8"),
        "Nothing to change.\n"
    );
    assert_eq!(
        String::from_utf8(output.stderr).expect("CLI stderr should be UTF-8"),
        "turn 1: complete\n"
    );
    let request = server.take_request();
    let body: serde_json::Value =
        serde_json::from_str(&request.body).expect("the model request should be JSON");
    assert_eq!(
        body["messages"][1]["content"],
        "Inspect the repository and finish without a change."
    );
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .expect("the system message should contain the prompt")
            .contains(root.path().to_str().unwrap())
    );
    let names = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Read", "Write", "Edit", "Glob", "Grep", "Bash"]);
    assert_eq!(body["tool_choice"], "auto");
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn cli_tool_turn_respects_the_generation_limit() {
    let limited_root = TempDir::new().expect("the turn-limit test should create a repository");
    fs::write(limited_root.path().join("Cargo.toml"), "[package]\n")
        .expect("the turn-limit test should seed searchable content");
    let search_response =
        function_call_response("Grep", "{\"pattern\":\"package\",\"path\":\"Cargo.toml\"}");
    let mut search_server = FakeHttpServer::new("200 OK", Vec::new(), &search_response);
    let limited = harness_command()
        .current_dir(limited_root.path())
        .args([
            "run",
            "--task",
            "Search once.",
            "--base-url",
            search_server.endpoint(),
            "--model",
            "test-model",
            "--max-turns",
            "1",
        ])
        .output()
        .expect("the harness CLI should enforce the turn limit");
    assert_eq!(limited.status.code(), Some(2));
    assert!(limited.stdout.is_empty());
    assert_eq!(
        String::from_utf8(limited.stderr).expect("CLI stderr should be UTF-8"),
        "turn 1: 1 tool result (0 errors)\nturn limit reached after 1 turn\n"
    );
    search_server.take_request();
}

#[test]
fn cli_second_request_contains_assistant_call_and_correlated_tool_result() {
    let root = TempDir::new().expect("the CLI test should create a temporary repository");
    fs::write(root.path().join("input.txt"), "alpha\nbeta\n")
        .expect("the CLI test should seed a readable file");
    let server = FakeHttpSequenceServer::new(vec![
        function_call_response("Read", "{\"file_path\":\"input.txt\"}"),
        assistant_text_response("Read completed."),
    ]);

    let output = harness_command()
        .current_dir(root.path())
        .args([
            "run",
            "--task",
            "Read input.txt.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .output()
        .expect("the conversation CLI should complete two model turns");

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Read completed.\n"
    );
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "turn 1: 1 tool result (0 errors)\nturn 2: complete\n"
    );
    let requests = server.take_requests(2);
    let second: serde_json::Value = serde_json::from_str(&requests[1].body).unwrap();
    let roles = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
    assert_eq!(second["messages"][2]["tool_calls"][0]["id"], "call_cli");
    assert_eq!(second["messages"][3]["tool_call_id"], "call_cli");
    assert!(
        second["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("alpha")
    );
}

#[test]
fn cli_rejects_zero_turns_before_model_generation() {
    let output = harness_command()
        .args([
            "run",
            "--task",
            "Inspect the repository.",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "test-model",
            "--max-turns",
            "0",
        ])
        .output()
        .expect("the harness binary should validate its arguments");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).expect("CLI stderr should be UTF-8");
    assert!(stderr.contains("invalid value '0'"));
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RequireTestsState {
    tests_required: bool,
}

#[derive(Debug, Clone)]
struct RequireTestsAfterEditPolicy {
    profile: ModelProfile,
}

impl AgentPolicy for RequireTestsAfterEditPolicy {
    type State = RequireTestsState;

    fn identity(&self) -> Result<PolicyIdentity, PolicyError> {
        Ok(PolicyIdentity::new(
            "require_tests_after_edit",
            "0",
            serde_json::json!({"profile": self.profile}),
        ))
    }

    fn initialize(&self, _episode: &EpisodeSpec) -> Result<Self::State, PolicyError> {
        Ok(RequireTestsState {
            tests_required: false,
        })
    }

    fn plan(&self, state: &Self::State, _turn: PolicyTurn<'_>) -> Result<PolicyPlan, PolicyError> {
        let actions = if state.tests_required {
            ActionSpaceRefinement {
                read: ToolRule::Disabled,
                search: ToolRule::Disabled,
                edit: ToolRule::Disabled,
                run_tests: ToolRule::Inherit,
                finish: ToolRule::Disabled,
            }
        } else {
            ActionSpaceRefinement::default()
        };
        Ok(PolicyPlan {
            profile: self.profile.clone(),
            actions,
        })
    }

    fn update(&self, state: &Self::State, event: &PolicyEvent) -> Result<Self::State, PolicyError> {
        let mut next = state.clone();
        match event {
            PolicyEvent::WorkspaceChanged {
                previous: _previous,
                current: _current,
            } => {}
            PolicyEvent::CompilerFailure => {}
            PolicyEvent::ModelFailure => {}
            PolicyEvent::LoweringFailure => {}
            PolicyEvent::ContractViolation { action: _action } => {}
            PolicyEvent::Finish { finish: _finish } => {}
            PolicyEvent::ExecutionFailure { action: _action } => {}
            PolicyEvent::ActionObserved {
                action,
                observation: _observation,
            } => match action {
                Action::Edit(_edit) => next.tests_required = true,
                Action::RunTests(_run_tests) => next.tests_required = false,
                Action::Read(_read) => {}
                Action::Search(_search) => {}
                Action::Finish(_finish) => {}
            },
        }
        Ok(next)
    }
}

#[derive(Debug, Clone)]
struct EmptyActionSpacePolicy {
    profile: ModelProfile,
}

impl AgentPolicy for EmptyActionSpacePolicy {
    type State = ();

    fn identity(&self) -> Result<PolicyIdentity, PolicyError> {
        Ok(PolicyIdentity::new(
            "empty_action_space",
            "0",
            serde_json::json!({"profile": self.profile}),
        ))
    }

    fn initialize(&self, _episode: &EpisodeSpec) -> Result<Self::State, PolicyError> {
        Ok(())
    }

    fn plan(&self, _state: &Self::State, _turn: PolicyTurn<'_>) -> Result<PolicyPlan, PolicyError> {
        Ok(PolicyPlan {
            profile: self.profile.clone(),
            actions: ActionSpaceRefinement {
                read: ToolRule::Disabled,
                search: ToolRule::Disabled,
                edit: ToolRule::Disabled,
                run_tests: ToolRule::Disabled,
                finish: ToolRule::Disabled,
            },
        })
    }

    fn update(
        &self,
        _state: &Self::State,
        _event: &PolicyEvent,
    ) -> Result<Self::State, PolicyError> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct FailingUpdatePolicy {
    profile: ModelProfile,
}

impl AgentPolicy for FailingUpdatePolicy {
    type State = usize;

    fn identity(&self) -> Result<PolicyIdentity, PolicyError> {
        Ok(PolicyIdentity::new(
            "failing_update",
            "0",
            serde_json::json!({"profile": self.profile}),
        ))
    }

    fn initialize(&self, _episode: &EpisodeSpec) -> Result<Self::State, PolicyError> {
        Ok(7)
    }

    fn plan(&self, _state: &Self::State, _turn: PolicyTurn<'_>) -> Result<PolicyPlan, PolicyError> {
        Ok(PolicyPlan {
            profile: self.profile.clone(),
            actions: ActionSpaceRefinement::default(),
        })
    }

    fn update(
        &self,
        _state: &Self::State,
        _event: &PolicyEvent,
    ) -> Result<Self::State, PolicyError> {
        Err(PolicyError::new(
            PolicyStage::Update,
            "simulated transition failure",
        ))
    }
}

#[test]
fn policy_can_require_tests_after_each_edit_and_replay_the_transition() {
    let original = "pub fn retry() -> bool { false }\n";
    let workspace = InMemoryWorkspace::new(
        BTreeMap::from([(String::from("src/retry.rs"), String::from(original))]),
        BTreeMap::from([(String::from("tests/retry.rs::retry_passes"), true)]),
    );
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the source should have an authoritative reference");
    let test = workspace
        .test_ref("tests/retry.rs::retry_passes")
        .expect("the test should have an authoritative reference");
    let revision = workspace
        .current_revision(source)
        .expect("the source revision should be readable")
        .expect("the source should exist");
    let selected_profile = profile("policy-tools", ActionSurfaceProfile::StructuredJson);
    let policy = RequireTestsAfterEditPolicy {
        profile: selected_profile,
    };
    let actions = vec![
        Action::Read(Read::new(source)),
        Action::Edit(Edit::new(source, revision, "false", "true")),
        Action::RunTests(RunTests::new(vec![test])),
    ];
    let mut harness = AgentHarness::new(
        workspace,
        ScriptedModel::new(actions),
        TestingConstraintCompiler::new(),
        policy.clone(),
        EpisodeSpec::new("Fix retry behavior."),
    )
    .expect("the policy should initialize");

    assert_eq!(harness.step(), Ok(StepOutcome::Continue));
    assert_eq!(harness.step(), Ok(StepOutcome::Continue));
    assert_eq!(harness.step(), Ok(StepOutcome::Continue));

    let forced_turn = &harness.trace()[2];
    let resolution = forced_turn
        .resolution
        .as_ref()
        .expect("the successful plan should have a resolved action space");
    assert!(resolution.effective.read.is_none());
    assert!(resolution.effective.search.is_none());
    assert!(resolution.effective.edit.is_none());
    assert!(resolution.effective.run_tests.is_some());
    assert!(resolution.effective.finish.is_none());
    assert!(!harness.policy_state().tests_required);

    let edit_turn = &harness.trace()[1];
    assert_eq!(
        replay_policy_plan(&policy, &edit_turn.state_before, &edit_turn.turn)
            .expect("the saved planning inputs should replay"),
        edit_turn
            .plan
            .clone()
            .expect("the edit turn should contain its policy plan")
    );
    let PolicyTransitionTrace::Updated {
        state_before,
        event,
        state_after,
    } = &edit_turn.transition
    else {
        panic!("the edit observation should update policy state")
    };
    assert_eq!(state_before, &edit_turn.state_before);
    assert_eq!(
        replay_policy_update(&policy, state_before, event)
            .expect("the saved transition should replay"),
        *state_after
    );
}

#[test]
fn invalid_policy_plan_fails_closed_before_compilation_or_generation() {
    let workspace = InMemoryWorkspace::new(BTreeMap::new(), BTreeMap::new());
    let model = ScriptedModel::new(vec![Action::Finish(Finish::new(
        FinishStatus::Blocked,
        "No action is possible.",
    ))]);
    let policy = EmptyActionSpacePolicy {
        profile: profile("policy-tools", ActionSurfaceProfile::StructuredJson),
    };
    let mut harness = AgentHarness::new(
        workspace,
        model,
        TestingConstraintCompiler::new(),
        policy,
        EpisodeSpec::new("Inspect the workspace."),
    )
    .expect("the policy should initialize");

    let error = harness
        .step()
        .expect_err("an empty action space should fail before generation");

    assert_eq!(
        error,
        HarnessError::Refinement(harness::contract::RefinementError::EmptyActionSpace)
    );
    assert!(harness.model().contexts().is_empty());
    assert!(harness.compiler().history().is_empty());
    assert!(matches!(
        harness.trace()[0].outcome,
        TraceOutcome::RefinementFailure { .. }
    ));
}

#[test]
fn failed_policy_update_preserves_prior_state_and_records_real_observation() {
    let workspace = InMemoryWorkspace::new(
        BTreeMap::from([(
            String::from("src/retry.rs"),
            String::from("pub fn retry() {}\n"),
        )]),
        BTreeMap::new(),
    );
    let source = workspace
        .file_ref("src/retry.rs")
        .expect("the source should have an authoritative reference");
    let policy = FailingUpdatePolicy {
        profile: profile("policy-tools", ActionSurfaceProfile::StructuredJson),
    };
    let mut harness = AgentHarness::new(
        workspace,
        ScriptedModel::new(vec![Action::Read(Read::new(source))]),
        TestingConstraintCompiler::new(),
        policy,
        EpisodeSpec::new("Inspect retry behavior."),
    )
    .expect("the policy should initialize");

    let error = harness
        .step()
        .expect_err("the policy transition should fail atomically");

    assert_eq!(
        error,
        HarnessError::Policy(PolicyError::new(
            PolicyStage::Update,
            "simulated transition failure",
        ))
    );
    assert_eq!(*harness.policy_state(), 7);
    assert_eq!(harness.knowledge().file_snapshots.len(), 1);
    assert!(matches!(
        harness.trace()[0].transition,
        PolicyTransitionTrace::Failed { .. }
    ));
    assert!(matches!(
        harness.trace()[0].outcome,
        TraceOutcome::Action {
            outcome: ActionOutcome::Observation(_),
            ..
        }
    ));
}
