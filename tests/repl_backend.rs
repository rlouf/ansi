use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ansi::Harness;
use ansi::interpreter::{
    Interpreter, InterpreterCommand, InterpreterInspection, InterpreterOutcome, InterpreterRequest,
    RecordedOutput, StepBudget,
};
use ansi::provider::conversation::{AssistantMessage, ConversationMessage, ToolCall};
use ansi::provider::model::{
    CancellationToken, ConversationModel, ModelError, ModelEvent, ModelEventSink, ModelGeneration,
    ModelOutput, ModelRequest, ModelRequestMetadata, ModelRequestMode, ProviderResponseArtifact,
};
use ansi::runtime::agent::{AgentState, UserShellInvocation};
use ansi::runtime::context::{Prompt, PromptTransform};
use ansi::semantic::observation::CommandTermination;
use ansi::ui::line::{ActivityKind, CommandOutcome, ReplActivity, ReplOutput, UserShellCommand};
use base64::Engine as _;
use rusqlite::Connection;
use tempfile::TempDir;

struct ScriptedModel {
    output: VecDeque<ModelOutput>,
    streamed_delta: Option<String>,
    delay: Duration,
    captured_requests: Option<Arc<Mutex<Vec<ModelRequest>>>>,
}

impl ScriptedModel {
    fn new(messages: Vec<AssistantMessage>) -> Self {
        let mut output = VecDeque::new();
        for message in messages {
            output.push_back(ModelOutput {
                message,
                usage: None,
                timing: None,
                provider_response: None,
            });
        }
        Self {
            output,
            streamed_delta: None,
            delay: Duration::ZERO,
            captured_requests: None,
        }
    }

    fn capturing(messages: Vec<AssistantMessage>) -> (Self, Arc<Mutex<Vec<ModelRequest>>>) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut model = Self::new(messages);
        model.captured_requests = Some(Arc::clone(&captured));
        (model, captured)
    }

    fn streaming(message: AssistantMessage) -> Self {
        let delta = message.content().to_owned();
        let mut model = Self::new(vec![message]);
        model.streamed_delta = Some(delta);
        model
    }

    fn streaming_prefix(message: AssistantMessage, prefix: &str) -> Self {
        let mut model = Self::new(vec![message]);
        model.streamed_delta = Some(prefix.to_owned());
        model
    }

    fn with_provider_response(
        message: AssistantMessage,
        provider_response: ProviderResponseArtifact,
    ) -> Self {
        let mut model = Self::new(vec![message]);
        model.output.front_mut().unwrap().provider_response = Some(provider_response);
        model
    }

    fn delayed(message: AssistantMessage, delay: Duration) -> Self {
        let mut model = Self::new(vec![message]);
        model.delay = delay;
        model
    }

    fn next(&mut self) -> Result<ModelOutput, ModelError> {
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        let Some(output) = self.output.pop_front() else {
            return Err(ModelError::InvalidResponse {
                message: "script exhausted".to_owned(),
            });
        };
        Ok(output)
    }
}

impl ConversationModel for ScriptedModel {
    fn prepare_request(
        &self,
        prompt: Arc<Prompt>,
        mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        let metadata =
            ModelRequestMetadata::new("scripted", "test", serde_json::json!({"mode": mode}));
        let payload = serde_json::json!({
            "system_prompt": prompt.system_prompt(),
            "conversation": prompt.conversation(),
            "tools": prompt.tools(),
            "mode": mode,
        });
        Ok(ModelRequest::new(metadata, mode, prompt, payload))
    }

    fn generate<'a>(
        &'a mut self,
        request: &'a ModelRequest,
        events: &'a mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            if let Some(captured) = &self.captured_requests {
                captured
                    .lock()
                    .expect("captured request lock")
                    .push(request.clone());
            }
            let output = self.next()?;
            if let Some(delta) = &self.streamed_delta {
                events.emit(ModelEvent::AssistantTextDelta(delta.clone()));
            }
            Ok(output)
        })
    }
}

struct RejectingRequestModel;

impl ConversationModel for RejectingRequestModel {
    fn prepare_request(
        &self,
        _prompt: Arc<Prompt>,
        _mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        Err(ModelError::InvalidResponse {
            message: "request preparation failed".to_owned(),
        })
    }

    fn generate<'a>(
        &'a mut self,
        _request: &'a ModelRequest,
        _events: &'a mut dyn ModelEventSink,
        _cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async {
            Err(ModelError::InvalidResponse {
                message: "generation should not run".to_owned(),
            })
        })
    }
}

fn backend(
    root: &TempDir,
    model: ScriptedModel,
) -> Interpreter<ScriptedModel, ansi::SessionEnvironment> {
    let harness = Harness::builtin().unwrap();
    let session = harness.session(root.path(), None).unwrap();
    let agent = session.into_interactive_agent(model);
    Interpreter::new(agent, StepBudget::Unlimited)
}

fn inspected_request(
    backend: &mut Interpreter<ScriptedModel, ansi::SessionEnvironment>,
    turn: u64,
) -> ModelRequest {
    let mut output = Vec::new();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Request(Some(turn))),
            &mut |event| output.push(event),
        )
        .expect("request inspection");
    let [ReplOutput::Inspection(InterpreterInspection::Request(attempt))] = output.as_slice()
    else {
        panic!("turn {turn} should have one inspected model request");
    };
    attempt.request.clone()
}

fn agent<M: ConversationModel>(
    root: &std::path::Path,
    model: M,
) -> ansi::runtime::agent::CodingAgent<M, ansi::SessionEnvironment> {
    let harness = Harness::builtin().unwrap();
    let session = harness.session(root, None).unwrap();
    session.into_interactive_agent(model)
}

fn agent_with_prompt_transform<M: ConversationModel>(
    root: &std::path::Path,
    model: M,
    transform: PromptTransform,
) -> ansi::runtime::agent::CodingAgent<M, ansi::SessionEnvironment> {
    agent(root, model).with_prompt_transform(transform)
}

fn durable_output(output: &[ReplOutput]) -> Vec<ReplOutput> {
    let mut durable = Vec::new();
    for event in output {
        match event {
            ReplOutput::Activity(_activity) | ReplOutput::ActivityFinished(_activity) => {}
            ReplOutput::AssistantText(_)
            | ReplOutput::AssistantDelta(_)
            | ReplOutput::ShellCommand(_)
            | ReplOutput::CommandOutput(_)
            | ReplOutput::CommandResult(_)
            | ReplOutput::FileEdited(_)
            | ReplOutput::Status(_)
            | ReplOutput::Inspection(_)
            | ReplOutput::Notice(_)
            | ReplOutput::Error(_) => durable.push(event.clone()),
        }
    }
    durable
}

#[test]
fn backend_preserves_the_agent_across_user_prompts() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(vec![
        AssistantMessage::text("First."),
        AssistantMessage::text("Second."),
    ]);
    let mut backend = backend(&root, model);
    let mut output = Vec::new();

    assert_eq!(
        backend
            .submit(InterpreterRequest::Text("one".to_owned()), &mut |event| {
                output.push(event)
            })
            .unwrap(),
        InterpreterOutcome::Continue
    );
    assert_eq!(
        backend
            .submit(InterpreterRequest::Text("two".to_owned()), &mut |event| {
                output.push(event)
            })
            .unwrap(),
        InterpreterOutcome::Continue
    );
    assert_eq!(
        durable_output(&output),
        vec![
            ReplOutput::AssistantText("First.".to_owned()),
            ReplOutput::AssistantText("Second.".to_owned()),
        ]
    );
    assert_eq!(backend.agent().conversation().messages().len(), 4);
    assert!(!backend.agent().session_events().is_empty());
}

#[test]
fn backend_renders_capability_activity_before_the_terminal_message() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(vec![
        AssistantMessage::new(
            "",
            vec![ToolCall::new(
                "call_1",
                "bash",
                r#"{"command":"printf hello"}"#,
            )],
        ),
        AssistantMessage::text("Done."),
    ]);
    let mut backend = backend(&root, model);
    let mut output = Vec::new();

    backend
        .submit(
            InterpreterRequest::Text("run it".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();

    let output = durable_output(&output);
    assert_eq!(
        output[0],
        ReplOutput::ShellCommand("printf hello".to_owned())
    );
    let ReplOutput::CommandResult(result) = &output[1] else {
        panic!("the command should produce one compact result");
    };
    assert_eq!(result.outcome, CommandOutcome::Succeeded);
    assert_eq!(result.captured_lines, 1);
    assert_eq!(result.excerpt, vec![String::from("hello")]);
    assert_eq!(output[2], ReplOutput::AssistantText("Done.".to_owned()));
}

#[test]
fn captured_shell_activity_enters_the_next_model_context() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(vec![AssistantMessage::text("I see it.")]);
    let mut backend = backend(&root, model);

    backend
        .submit(
            InterpreterRequest::Shell(UserShellCommand::Captured(
                "printf 'failure details'".to_owned(),
            )),
            &mut |_event| {},
        )
        .unwrap();

    let [ConversationMessage::User(shell_context)] = backend.agent().conversation().messages()
    else {
        panic!("manual shell should append one user-role context message");
    };
    assert!(
        shell_context
            .content()
            .contains("$ printf 'failure details'")
    );
    assert!(shell_context.content().contains("failure details"));

    backend
        .submit(
            InterpreterRequest::Text("Fix that failure".to_owned()),
            &mut |_event| {},
        )
        .unwrap();

    let messages = backend.agent().conversation().messages();
    assert_eq!(messages.len(), 3);
    let ConversationMessage::User(follow_up) = &messages[1] else {
        panic!("the explicit follow-up should remain a user message");
    };
    assert_eq!(follow_up.content(), "Fix that failure");
}

#[test]
fn inherited_shell_requires_a_real_terminal() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(Vec::new());
    let mut backend = backend(&root, model);

    let error = backend
        .submit(
            InterpreterRequest::Shell(UserShellCommand::Inherited(UserShellInvocation::Command(
                "printf live".to_owned(),
            ))),
            &mut |_event| {},
        )
        .unwrap_err();

    assert!(error.to_string().contains("use `!!command`"));
    assert_eq!(backend.next_turn(), 1);
}

#[test]
fn action_start_is_emitted_before_the_command_executes() {
    let root = TempDir::new().unwrap();
    let marker = root.path().join("started-after-event");
    let model = ScriptedModel::new(Vec::new());
    let mut backend = backend(&root, model);
    let mut saw_start = false;

    backend
        .submit(
            InterpreterRequest::Shell(UserShellCommand::Captured(
                "printf ready > started-after-event".to_owned(),
            )),
            &mut |event| {
                if let ReplOutput::ShellCommand(_) = event {
                    assert!(!marker.exists());
                    saw_start = true;
                }
            },
        )
        .unwrap();

    assert!(saw_start);
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "ready");
}

#[test]
fn backend_does_not_duplicate_genuinely_streamed_text() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::streaming(AssistantMessage::text("streamed"));
    let mut backend = backend(&root, model);
    let mut output = Vec::new();

    backend
        .submit(
            InterpreterRequest::Text("answer".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();

    assert_eq!(
        durable_output(&output),
        vec![ReplOutput::AssistantDelta("streamed".to_owned())]
    );
}

#[test]
fn backend_appends_the_unstreamed_final_suffix() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::streaming_prefix(
        AssistantMessage::text("streamed and complete"),
        "streamed",
    );
    let mut backend = backend(&root, model);
    let mut output = Vec::new();

    backend
        .submit(
            InterpreterRequest::Text("answer".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();

    assert_eq!(
        durable_output(&output),
        vec![
            ReplOutput::AssistantDelta("streamed".to_owned()),
            ReplOutput::AssistantDelta(" and complete".to_owned()),
        ]
    );
}

#[test]
fn elapsed_thinking_updates_arrive_while_the_model_is_blocked() {
    let root = TempDir::new().unwrap();
    let model =
        ScriptedModel::delayed(AssistantMessage::text("done"), Duration::from_millis(1_100));
    let mut backend = backend(&root, model);
    let mut output = Vec::new();

    backend
        .submit(InterpreterRequest::Text("wait".to_owned()), &mut |event| {
            output.push(event)
        })
        .unwrap();

    let mut saw_start = false;
    let mut saw_elapsed = false;
    let mut saw_finished = false;
    for event in &output {
        if let ReplOutput::Activity(ReplActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 0,
        }) = event
        {
            saw_start = true;
        }
        if let ReplOutput::Activity(ReplActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis,
        }) = event
            && *elapsed_millis >= 1_000
        {
            saw_elapsed = true;
        }
        if let ReplOutput::ActivityFinished(ReplActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis,
        }) = event
            && *elapsed_millis >= 1_000
        {
            saw_finished = true;
        }
    }
    assert!(saw_start);
    assert!(saw_elapsed);
    assert!(saw_finished);
}

#[test]
fn elapsed_running_updates_arrive_while_bash_is_blocked() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(Vec::new());
    let mut backend = backend(&root, model);
    let mut output = Vec::new();

    backend
        .submit(
            InterpreterRequest::Shell(UserShellCommand::Captured(
                "sleep 1.1; printf done".to_owned(),
            )),
            &mut |event| output.push(event),
        )
        .unwrap();

    let mut saw_elapsed = false;
    for event in &output {
        if let ReplOutput::Activity(ReplActivity {
            kind: ActivityKind::Running,
            elapsed_millis,
        }) = event
            && *elapsed_millis >= 1_000
        {
            saw_elapsed = true;
        }
    }
    assert!(saw_elapsed);
    let output = durable_output(&output);
    let ReplOutput::CommandResult(result) = &output[1] else {
        panic!("the command should produce one compact result");
    };
    assert!(result.duration_millis >= 1_000);
}

#[test]
fn file_read_has_a_running_activity_boundary() {
    let root = TempDir::new().unwrap();
    std::fs::write(root.path().join("input.txt"), "contents").unwrap();
    let model = ScriptedModel::new(vec![
        AssistantMessage::new(
            "",
            vec![ToolCall::new("call_1", "read", r#"{"path":"input.txt"}"#)],
        ),
        AssistantMessage::text("Done."),
    ]);
    let mut backend = backend(&root, model);
    let mut output = Vec::new();

    backend
        .submit(
            InterpreterRequest::Text("read it".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();

    let mut saw_status = false;
    let mut saw_start = false;
    let mut saw_finished = false;
    for event in &output {
        if let ReplOutput::Status(status) = event
            && status.starts_with("reading ")
        {
            saw_status = true;
        }
        if let ReplOutput::Activity(ReplActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 0,
        }) = event
        {
            saw_start = true;
        }
        if let ReplOutput::ActivityFinished(ReplActivity {
            kind: ActivityKind::Running,
            elapsed_millis: _elapsed_millis,
        }) = event
        {
            saw_finished = true;
        }
    }
    assert!(saw_status);
    assert!(saw_start);
    assert!(saw_finished);
}

#[test]
fn failed_output_is_compact_but_remains_available_for_inspection() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(Vec::new());
    let mut backend = backend(&root, model);
    let command = concat!(
        "printf 'out1\\nout2\\nout3\\nout4\\nout5\\nout6\\n'; ",
        "printf 'err1\\nerr2\\nerr3\\nerr4\\nerr5\\nerr6\\n' >&2; exit 2"
    );
    let mut output = Vec::new();

    backend
        .submit(
            InterpreterRequest::Shell(UserShellCommand::Captured(command.to_owned())),
            &mut |event| output.push(event),
        )
        .unwrap();

    let compact = durable_output(&output);
    let ReplOutput::CommandResult(result) = &compact[1] else {
        panic!("the command should produce one compact result");
    };
    assert_eq!(result.outcome, CommandOutcome::Failed);
    assert_eq!(result.exit_code, Some(2));
    assert_eq!(result.captured_lines, 12);
    assert_eq!(
        result.excerpt,
        vec![
            String::from("err2"),
            String::from("err3"),
            String::from("err4"),
            String::from("err5"),
            String::from("err6"),
        ]
    );
    let [ConversationMessage::User(context)] = backend.agent().conversation().messages() else {
        panic!("captured output should enter one user context message");
    };
    assert!(context.content().contains("out1"));
    assert!(context.content().contains("err1"));

    let mut output = Vec::new();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Output(1)),
            &mut |event| output.push(event),
        )
        .unwrap();
    let [ReplOutput::Inspection(InterpreterInspection::CommandOutput(inspection))] =
        output.as_slice()
    else {
        panic!("full output should remain structured inspection data");
    };
    assert_eq!(inspection.turn, 1);
    let [command_output] = inspection.commands.as_slice() else {
        panic!("the turn should contain one command");
    };
    assert!(command_output.stdout.contains("out1"));
    assert!(command_output.stderr.contains("err1"));
    assert_eq!(command_output.command, command);
    assert_eq!(
        command_output.termination,
        CommandTermination::Exited { code: 2 }
    );
}

#[test]
fn history_and_show_use_recorded_repl_turns() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(vec![
        AssistantMessage::new(
            "",
            vec![ToolCall::new(
                "call_1",
                "bash",
                r#"{"command":"printf inspected"}"#,
            )],
        ),
        AssistantMessage::text("answer"),
    ]);
    let mut backend = backend(&root, model);
    backend
        .submit(
            InterpreterRequest::Text("question".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    let mut output = Vec::new();

    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::History),
            &mut |event| output.push(event),
        )
        .unwrap();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Show(1)),
            &mut |event| output.push(event),
        )
        .unwrap();

    let [
        ReplOutput::Inspection(InterpreterInspection::History(history)),
        ReplOutput::Inspection(InterpreterInspection::Turn(turn)),
    ] = output.as_slice()
    else {
        panic!("history and turn replay should remain structured");
    };
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].turn, 1);
    assert_eq!(history[0].input, "question");
    assert_eq!(turn.turn, 1);
    assert_eq!(turn.input, "question");
    assert_eq!(
        turn.output[0],
        RecordedOutput::ShellCommand("printf inspected".to_owned())
    );
    let RecordedOutput::CommandResult(result) = &turn.output[1] else {
        panic!("the detailed replay should retain the command result");
    };
    assert_eq!(result.outcome, CommandOutcome::Succeeded);
    assert_eq!(result.excerpt, ["inspected"]);
    assert_eq!(
        turn.output[2],
        RecordedOutput::AssistantText("answer".to_owned())
    );
}

#[test]
fn diff_is_transient_and_does_not_consume_a_numbered_turn() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(Vec::new());
    let mut backend = backend(&root, model);
    let conversation = backend.agent().conversation().clone();

    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Diff),
            &mut |_event| {},
        )
        .unwrap();

    assert_eq!(backend.next_turn(), 1);
    assert_eq!(backend.agent().conversation(), &conversation);
    let mut output = Vec::new();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::History),
            &mut |event| output.push(event),
        )
        .unwrap();
    assert_eq!(
        output,
        vec![ReplOutput::Inspection(InterpreterInspection::History(
            Vec::new()
        ))]
    );
}

#[test]
fn diff_is_persisted_as_an_unnumbered_session_event() {
    let root = TempDir::new().unwrap();
    let store = root.path().join("state/diff-events.sqlite");
    let initial = agent(root.path(), ScriptedModel::new(Vec::new()));
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();

    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Diff),
            &mut |_event| {},
        )
        .unwrap();

    assert_eq!(backend.next_turn(), 1);
    drop(backend);
    let connection = Connection::open(store).unwrap();
    let events = connection
        .query_row(
            "SELECT COUNT(*) FROM object_indexes WHERE namespace LIKE 'ansi.workspace.%.events'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(events, 1);
}

#[test]
fn context_renders_the_next_prompt() {
    let root = TempDir::new().unwrap();
    let mut preview_agent = agent(root.path(), ScriptedModel::new(Vec::new()));
    let preview = preview_agent.preview_prompt().unwrap();
    let prompt = preview.prompt().clone();
    let model = ScriptedModel::new(Vec::new());
    let mut backend = backend(&root, model);
    let mut output = Vec::new();
    let conversation = backend.agent().conversation().clone();
    let knowledge = backend.agent().knowledge().clone();
    let trajectory = backend.agent().trajectory().clone();

    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Context),
            &mut |event| output.push(event),
        )
        .unwrap();

    let [ReplOutput::Inspection(InterpreterInspection::Context(context))] = output.as_slice()
    else {
        panic!("the next prompt should remain structured inspection data");
    };
    assert_eq!(context.prompt().system_prompt(), prompt.system_prompt());
    assert_eq!(
        context.prompt().conversation().messages(),
        prompt.conversation().messages()
    );
    assert_eq!(context.prompt().tools(), prompt.tools());
    assert_eq!(context.action_domain(), preview.action_domain());
    assert_eq!(context.schema_mode(), preview.schema_mode());
    assert_eq!(
        context.estimated_input_tokens(),
        preview.estimated_input_tokens()
    );
    let serialized = serde_json::to_value(InterpreterInspection::Context(context.clone())).unwrap();
    assert_eq!(serialized["data"]["system_prompt"], prompt.system_prompt());
    assert_eq!(serialized["data"]["messages"], serde_json::json!([]));
    assert!(serialized["data"].get("prompt").is_none());
    assert!(serialized["data"].get("conversation").is_none());
    let round_trip: InterpreterInspection = serde_json::from_value(serialized).unwrap();
    assert_eq!(round_trip, InterpreterInspection::Context(context.clone()));
    assert!(!prompt.system_prompt().is_empty());
    assert!(prompt.conversation().messages().is_empty());
    assert!(!prompt.tools().is_empty());
    assert!(preview.estimated_input_tokens() > 0);
    assert_eq!(backend.next_turn(), 1);
    assert_eq!(backend.agent().conversation(), &conversation);
    assert_eq!(backend.agent().knowledge(), &knowledge);
    assert_eq!(backend.agent().trajectory(), trajectory);
}

#[test]
fn request_commands_inspect_and_compare_dispatched_payloads() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(vec![
        AssistantMessage::text("first answer"),
        AssistantMessage::text("second answer"),
    ]);
    let mut backend = backend(&root, model);
    backend
        .submit(
            InterpreterRequest::Text("first prompt".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    backend
        .submit(
            InterpreterRequest::Text("second prompt".to_owned()),
            &mut |_event| {},
        )
        .unwrap();

    let mut output = Vec::new();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Request(Some(1))),
            &mut |event| output.push(event),
        )
        .unwrap();
    let [ReplOutput::Inspection(InterpreterInspection::Request(request))] = output.as_slice()
    else {
        panic!("request should remain structured inspection data");
    };
    assert_eq!(request.turn, 1);
    assert!(request.request.payload_hash().starts_with("b3:"));
    let ConversationMessage::User(first_prompt) =
        &request.request.prompt().conversation().messages()[0]
    else {
        panic!("the dispatched prompt should begin with its user message");
    };
    assert_eq!(first_prompt.content(), "first prompt");
    assert!(
        request
            .request
            .payload()
            .to_string()
            .contains("first prompt")
    );

    output.clear();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::RequestDiff {
                before: 1,
                after: 2,
            }),
            &mut |event| output.push(event),
        )
        .unwrap();
    let [ReplOutput::Inspection(InterpreterInspection::RequestDiff { before, after })] =
        output.as_slice()
    else {
        panic!("request diff should remain structured inspection data");
    };
    assert_eq!(before.turn, 1);
    assert_eq!(after.turn, 2);
    assert_ne!(
        before.request.prompt().conversation().cursor(),
        after.request.prompt().conversation().cursor()
    );
    assert_ne!(before.request.payload_hash(), after.request.payload_hash());
}

#[test]
fn persisted_turn_releases_runtime_events_but_remains_inspectable() {
    let root = TempDir::new().unwrap();
    let store = root.path().join("state/released-events.sqlite");
    let initial = agent(
        root.path(),
        ScriptedModel::new(vec![
            AssistantMessage::new(
                "",
                vec![ToolCall::new(
                    "command",
                    "bash",
                    r#"{"command":"printf persisted"}"#,
                )],
            ),
            AssistantMessage::text("done"),
        ]),
    );
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();

    backend
        .submit(
            InterpreterRequest::Text("run it".to_owned()),
            &mut |_event| {},
        )
        .unwrap();

    assert!(backend.agent().session_events().is_empty());
    let mut output = Vec::new();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Request(Some(1))),
            &mut |event| output.push(event),
        )
        .unwrap();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Output(1)),
            &mut |event| output.push(event),
        )
        .unwrap();

    let [
        ReplOutput::Inspection(InterpreterInspection::Request(request)),
        ReplOutput::Inspection(InterpreterInspection::CommandOutput(commands)),
    ] = output.as_slice()
    else {
        panic!("persisted request and command output should remain inspectable");
    };
    assert_eq!(request.turn, 2);
    assert_eq!(commands.turn, 1);
    assert_eq!(commands.commands.len(), 1);
    assert_eq!(commands.commands[0].stdout, "persisted");
}

#[test]
fn persisted_turns_keep_only_store_backed_event_history() {
    const TURNS: usize = 12;

    let root = TempDir::new().unwrap();
    std::fs::write(root.path().join("large.txt"), "x".repeat(200_000)).unwrap();
    let store = root.path().join("state/bounded-events.sqlite");
    let mut messages = Vec::new();
    for turn in 1..=TURNS {
        messages.push(AssistantMessage::new(
            "",
            vec![ToolCall::new(
                format!("large-read-{turn}"),
                "bash",
                r#"{"command":"cat large.txt"}"#,
            )],
        ));
        messages.push(AssistantMessage::text(format!("done {turn}")));
    }
    let initial = agent(root.path(), ScriptedModel::new(messages));
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();

    for turn in 1..=TURNS {
        backend
            .submit(
                InterpreterRequest::Text(format!("turn {turn}")),
                &mut |_event| {},
            )
            .unwrap();
        assert!(backend.agent().session_events().is_empty());
    }

    let mut output = Vec::new();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Request(Some(1))),
            &mut |event| output.push(event),
        )
        .unwrap();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Output(1)),
            &mut |event| output.push(event),
        )
        .unwrap();

    let [
        ReplOutput::Inspection(InterpreterInspection::Request(request)),
        ReplOutput::Inspection(InterpreterInspection::CommandOutput(commands)),
    ] = output.as_slice()
    else {
        panic!("released historical payloads should load from the store");
    };
    assert_eq!(request.turn, 2);
    assert_eq!(commands.turn, 1);
    assert_eq!(commands.commands.len(), 1);
    assert!(commands.commands[0].stdout.starts_with("xxxx"));
}

#[test]
fn fork_and_switch_restore_named_conversation_branches() {
    let root = TempDir::new().unwrap();
    let initial = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("first")]),
    );
    let path = root.path().to_path_buf();
    let mut scripts = VecDeque::from([
        vec![AssistantMessage::text("fork answer")],
        vec![AssistantMessage::text("main answer")],
    ]);
    let mut backend =
        Interpreter::with_session_factory(initial, StepBudget::Unlimited, move || {
            let Some(script) = scripts.pop_front() else {
                return Err("session script exhausted".to_owned());
            };
            Ok(agent(&path, ScriptedModel::new(script)))
        });
    backend
        .submit(
            InterpreterRequest::Text("first prompt".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    let mut output = Vec::new();

    let action = backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Fork(1)),
            &mut |event| output.push(event),
        )
        .unwrap();
    assert_eq!(
        action,
        InterpreterOutcome::SessionChanged("fork-1".to_owned())
    );
    assert!(output.contains(&ReplOutput::Notice(
        "forked context from turn 1 as fork-1 · workspace shared".to_owned()
    )));
    backend
        .submit(
            InterpreterRequest::Text("fork prompt".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();
    let action = backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Switch("main".to_owned())),
            &mut |event| output.push(event),
        )
        .unwrap();
    assert_eq!(
        action,
        InterpreterOutcome::SessionChanged("main".to_owned())
    );
    backend
        .submit(
            InterpreterRequest::Text("main prompt".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();

    assert!(output.contains(&ReplOutput::AssistantText("fork answer".to_owned())));
    assert!(output.contains(&ReplOutput::AssistantText("main answer".to_owned())));
    assert_eq!(backend.next_turn(), 3);
}

#[test]
fn explicit_session_store_restores_history_and_conversation() {
    let root = TempDir::new().unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let initial = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("first")]),
    );
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(
            InterpreterRequest::Text("first prompt".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    drop(backend);

    let resumed = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("second")]),
    );
    let mut backend = Interpreter::new(resumed, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();

    assert_eq!(backend.next_turn(), 2);
    assert_eq!(backend.agent().conversation().messages().len(), 2);
    assert!(backend.agent().session_events().is_empty());
    let mut request = Vec::new();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Request(Some(1))),
            &mut |event| request.push(event),
        )
        .unwrap();
    assert!(matches!(
        request.as_slice(),
        [ReplOutput::Inspection(InterpreterInspection::Request(_))]
    ));
    let mut output = Vec::new();
    backend
        .submit(
            InterpreterRequest::Text("second prompt".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();
    assert_eq!(
        durable_output(&output),
        vec![ReplOutput::AssistantText("second".to_owned())]
    );
}

#[test]
fn text_submission_recovers_an_abandoned_running_turn() {
    let root = TempDir::new().unwrap();
    let harness = Harness::builtin().unwrap();
    let session = harness.session(root.path(), None).unwrap();
    let agent = session
        .into_agent(
            ScriptedModel::new(vec![AssistantMessage::text("recovered")]),
            "interrupted prompt",
        )
        .unwrap();
    let mut backend = Interpreter::new(agent, StepBudget::Unlimited);
    let mut output = Vec::new();

    backend
        .submit(
            InterpreterRequest::Text("replacement prompt".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();

    assert_eq!(backend.agent().state(), AgentState::AwaitingUser);
    assert_eq!(
        durable_output(&output),
        vec![ReplOutput::AssistantText("recovered".to_owned())]
    );
}

#[test]
fn fresh_session_store_defers_history_until_an_explicit_switch() {
    let root = TempDir::new().unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let initial = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("first")]),
    );
    let mut initial = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    initial
        .submit(
            InterpreterRequest::Text("first prompt".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    drop(initial);

    let fresh = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("fresh")]),
    );
    let path = root.path().to_path_buf();
    let mut backend = Interpreter::with_session_factory(fresh, StepBudget::Unlimited, move || {
        Ok(agent(
            &path,
            ScriptedModel::new(vec![AssistantMessage::text("resumed")]),
        ))
    })
    .with_fresh_session_store(&store);

    assert!(backend.session_name().starts_with("session-"));
    assert!(backend.agent().conversation().messages().is_empty());
    backend
        .submit(
            InterpreterRequest::Text("fresh prompt".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    let action = backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Switch("main".to_owned())),
            &mut |_event| {},
        )
        .unwrap();

    assert_eq!(
        action,
        InterpreterOutcome::SessionChanged("main".to_owned())
    );
    assert_eq!(backend.agent().conversation().messages().len(), 2);
    backend
        .submit(
            InterpreterRequest::Text("continue".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    assert_eq!(backend.agent().conversation().messages().len(), 4);
}

#[test]
fn empty_fresh_sessions_are_not_persisted() {
    let root = TempDir::new().unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let empty = agent(root.path(), ScriptedModel::new(Vec::new()));
    let mut empty = Interpreter::new(empty, StepBudget::Unlimited).with_fresh_session_store(&store);
    assert!(!store.exists());
    assert!(empty.session_name().starts_with("session-"));
    assert_eq!(empty.session_name().len(), "session-".len() + 16);
    let session = empty.session_name().to_owned();
    let mut output = Vec::new();
    empty
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Sessions),
            &mut |event| output.push(event),
        )
        .unwrap();
    assert!(store.exists());
    let [ReplOutput::Inspection(InterpreterInspection::Sessions(sessions))] = output.as_slice()
    else {
        panic!("sessions should remain structured inspection data");
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, session);
    assert!(sessions[0].current);
    drop(empty);
    let connection = Connection::open(&store).unwrap();
    let stored = connection
        .query_row(
            "SELECT COUNT(*) FROM refs WHERE name LIKE 'session/%/session-%'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(stored, 0);
    drop(connection);

    let initial = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("first")]),
    );
    let mut initial = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    initial
        .submit(
            InterpreterRequest::Text("first prompt".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    drop(initial);

    let fresh = agent(root.path(), ScriptedModel::new(Vec::new()));
    let fresh = Interpreter::new(fresh, StepBudget::Unlimited).with_fresh_session_store(&store);
    assert!(fresh.session_name().starts_with("session-"));
    drop(fresh);
    let connection = Connection::open(&store).unwrap();
    let stored = connection
        .query_row(
            "SELECT COUNT(*) FROM refs WHERE name LIKE 'session/%/session-%'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(stored, 0);
    drop(connection);

    let fresh = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("saved")]),
    );
    let mut fresh = Interpreter::new(fresh, StepBudget::Unlimited).with_fresh_session_store(&store);
    let saved_session = fresh.session_name().to_owned();
    fresh
        .submit(
            InterpreterRequest::Text("save this".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    drop(fresh);

    let next = agent(root.path(), ScriptedModel::new(Vec::new()));
    let next = Interpreter::new(next, StepBudget::Unlimited).with_fresh_session_store(&store);
    assert_ne!(next.session_name(), saved_session);
    let connection = Connection::open(&store).unwrap();
    let stored = connection
        .query_row(
            "SELECT COUNT(*) FROM refs WHERE name LIKE 'session/%/session-%'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(stored, 1);
}

#[test]
fn named_session_store_rejects_an_unknown_session() {
    let root = TempDir::new().unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let agent = agent(root.path(), ScriptedModel::new(Vec::new()));

    let error = Interpreter::new(agent, StepBudget::Unlimited)
        .with_named_session_store(&store, "missing".to_owned())
        .err()
        .unwrap();

    assert!(error.to_string().contains("session missing does not exist"));
}

#[test]
fn sqlite_session_store_records_the_request_attempt_response_graph() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let (model, captured_requests) = ScriptedModel::capturing(vec![
        AssistantMessage::text("first"),
        AssistantMessage::text("second"),
    ]);
    let initial = agent(&workspace, model);
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(InterpreterRequest::Text("one".to_owned()), &mut |_event| {})
        .unwrap();
    backend
        .submit(InterpreterRequest::Text("two".to_owned()), &mut |_event| {})
        .unwrap();
    let expected_tools = i64::try_from(backend.agent().tool_definitions().len()).unwrap();
    let expected_requests = captured_requests.lock().unwrap().clone();
    assert_eq!(expected_requests.len(), 2);
    for (index, expected) in expected_requests.iter().enumerate() {
        let turn = u64::try_from(index).unwrap() + 1;
        assert_eq!(inspected_request(&mut backend, turn), *expected);
    }
    drop(backend);

    let connection = Connection::open(&store).unwrap();
    let domains = object_kind_count(&connection, "ansi.action_domain");
    let tools = object_kind_count(&connection, "ansi.model_tool_definition");
    let requests = object_kind_count(&connection, "ansi.model_request");
    let attempts = object_kind_count(&connection, "ansi.model_attempt");
    let journal_events = object_kind_count(&connection, "ansi.agent_session_event");
    let session_events = connection
        .query_row(
            "SELECT COUNT(*) FROM objects WHERE kind = 'ansi.session_event' AND schema = 'ansi.session_event.v2'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    let acceptances = connection
        .query_row(
            "SELECT COUNT(*) FROM derivations WHERE producer = 'AssistantAcceptance:v1'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(domains, 1);
    assert_eq!(
        object_schema_count(&connection, "ansi.action_domain", "ansi.action_domain.v2"),
        1
    );
    assert_eq!(tools, expected_tools);
    assert_eq!(requests, 2);
    assert_eq!(
        object_schema_count(&connection, "ansi.model_request", "ansi.model_request.v3"),
        2
    );
    assert_eq!(attempts, 2);
    assert_eq!(
        object_schema_count(&connection, "ansi.model_attempt", "ansi.model_attempt.v3"),
        2
    );
    assert_eq!(
        object_link_count(&connection, "ansi.model_request"),
        2 * (expected_tools + 2)
    );
    assert_eq!(
        object_links_to_kind_count(&connection, "ansi.model_request", "ansi.system_prompt"),
        2
    );
    assert_eq!(
        object_links_to_kind_count(
            &connection,
            "ansi.model_request",
            "ansi.conversation_prefix"
        ),
        2
    );
    assert_eq!(
        object_links_to_kind_count(
            &connection,
            "ansi.model_request",
            "ansi.model_tool_definition"
        ),
        2 * expected_tools
    );
    assert_eq!(object_link_count(&connection, "ansi.model_attempt"), 4);
    assert_eq!(
        object_links_to_kind_count(&connection, "ansi.model_attempt", "ansi.model_request"),
        2
    );
    assert_eq!(
        object_links_to_kind_count(&connection, "ansi.model_attempt", "ansi.action_domain"),
        2
    );
    assert_eq!(object_kind_count(&connection, "ansi.model_output"), 2);
    assert_eq!(
        object_schema_count(&connection, "ansi.model_output", "ansi.model_output.v1"),
        2
    );
    assert_eq!(acceptances, 2);
    assert_eq!(
        derivation_input_count(&connection, "ProviderGeneration:v1"),
        2
    );
    assert_eq!(
        derivation_inputs_from_kind_count(
            &connection,
            "ProviderGeneration:v1",
            "ansi.model_attempt"
        ),
        2
    );
    assert_eq!(
        derivation_outputs_of_kind_count(&connection, "ProviderGeneration:v1", "ansi.model_output"),
        2
    );
    assert_eq!(
        derivation_inputs_from_kind_count(
            &connection,
            "AssistantAcceptance:v1",
            "ansi.model_output"
        ),
        2
    );
    assert_eq!(
        derivation_outputs_of_kind_count(
            &connection,
            "AssistantAcceptance:v1",
            "ansi.conversation_message"
        ),
        2
    );
    assert_eq!(attempts_with_exactly_one_model_outcome(&connection), 2);
    assert_eq!(derivation_producer_count(&connection, "ModelFailure:v1"), 0);
    assert_eq!(object_kind_count(&connection, "ansi.coding_trace_event"), 0);
    assert_eq!(object_kind_count(&connection, "ansi.turn_trace"), 0);
    assert_eq!(object_kind_count(&connection, "ansi.prompt"), 0);
    let prompt_build_derivations = connection
        .query_row(
            "SELECT COUNT(*) FROM derivations WHERE producer LIKE 'PromptBuild%'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(prompt_build_derivations, 0);
    assert_eq!(
        derivation_producer_count(&connection, "PromptCompilation:v2"),
        0
    );
    assert_eq!(object_kind_count(&connection, "ansi.provider_request"), 0);
    assert_eq!(
        object_kind_count(&connection, "ansi.provider_request_payload"),
        0
    );
    assert_eq!(
        object_kind_count(&connection, "ansi.model_request_options"),
        0
    );
    assert_eq!(object_kind_count(&connection, "ansi.model_surface"), 0);
    assert_eq!(
        object_kind_count(&connection, "ansi.skill_invocation_basis"),
        0
    );
    assert!(journal_events > 0);
    assert_eq!(session_events, 2);

    for (request, links) in object_manifests(&connection, "ansi.model_request") {
        assert_manifest_link(&request, "system_prompt", &links);
        assert_manifest_link(&request, "conversation", &links);
        let Some(tools) = request.get("tools").and_then(serde_json::Value::as_array) else {
            panic!("the request manifest should store ordered tool object IDs");
        };
        for tool in tools {
            let Some(tool) = tool.as_str() else {
                panic!("each request tool should be an object ID");
            };
            assert!(contains_link(&links, tool));
        }
        assert!(request.get("metadata").is_some());
        assert!(request.get("mode").is_some());
        assert!(request.get("payload").is_some());
        assert!(request.get("payload_hash").is_some());
    }

    for (attempt, links) in object_manifests(&connection, "ansi.model_attempt") {
        assert_manifest_link(&attempt, "request", &links);
        assert_manifest_link(&attempt, "action_domain", &links);
        assert_eq!(links.len(), 2);
        assert!(attempt.get("id").is_some());
        assert!(attempt.get("turn").is_some());
        assert!(attempt.get("number").is_some());
        assert!(attempt.get("schema_mode").is_some());
    }

    drop(connection);
    let resumed = agent(&workspace, ScriptedModel::new(Vec::new()));
    let mut resumed = Interpreter::new(resumed, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    for (index, expected) in expected_requests.iter().enumerate() {
        let turn = u64::try_from(index).unwrap() + 1;
        let actual = inspected_request(&mut resumed, turn);
        assert_eq!(&actual, expected);
    }
}

#[test]
fn sqlite_session_store_links_exact_provider_outputs_and_response_documents() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let artifact = ProviderResponseArtifact::new(
        "scripted",
        serde_json::json!({"id": "response-1", "answer": "exact"}),
        Some("request-1".to_owned()),
    );
    let initial = agent(
        &workspace,
        ScriptedModel::with_provider_response(AssistantMessage::text("exact"), artifact),
    );
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(
            InterpreterRequest::Text("preserve it".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    drop(backend);

    let connection = Connection::open(&store).unwrap();
    assert_eq!(object_kind_count(&connection, "ansi.model_output"), 1);
    assert_eq!(object_kind_count(&connection, "ansi.provider_response"), 1);
    assert_eq!(
        object_links_to_kind_count(&connection, "ansi.model_output", "ansi.model_attempt"),
        1
    );
    assert_eq!(
        object_links_to_kind_count(&connection, "ansi.model_output", "ansi.provider_response"),
        1
    );
    let provider_responses = object_manifests(&connection, "ansi.provider_response");
    let [(provider_response, links)] = provider_responses.as_slice() else {
        panic!("one provider response should be stored");
    };
    assert!(links.is_empty());
    assert_eq!(
        provider_response
            .get("provider")
            .and_then(serde_json::Value::as_str),
        Some("scripted")
    );
    assert_eq!(
        provider_response
            .get("request_id")
            .and_then(serde_json::Value::as_str),
        Some("request-1")
    );
    drop(connection);

    let resumed = agent(&workspace, ScriptedModel::new(Vec::new()));
    Interpreter::new(resumed, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
}

#[test]
fn automatic_context_transform_is_linked_before_its_request_and_survives_rebuild() {
    const MAX_TOKENS: usize = 8_000;

    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let transform = PromptTransform::DropOldest {
        max_tokens: MAX_TOKENS,
    };
    let initial = agent_with_prompt_transform(
        &workspace,
        ScriptedModel::new(vec![
            AssistantMessage::text("x".repeat(40_000)),
            AssistantMessage::text("second answer"),
        ]),
        transform,
    );
    let path = workspace.clone();
    let mut backend =
        Interpreter::with_session_factory(initial, StepBudget::Unlimited, move || {
            Ok(agent_with_prompt_transform(
                &path,
                ScriptedModel::new(Vec::new()),
                transform,
            ))
        })
        .with_session_store(&store)
        .unwrap();

    backend
        .submit(
            InterpreterRequest::Text("first prompt".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    backend
        .submit(
            InterpreterRequest::Text("second prompt".to_owned()),
            &mut |_event| {},
        )
        .unwrap();

    assert!(backend.agent().context_transforms().is_empty());
    let canonical = backend.agent().conversation().clone();
    let model_conversation = backend.agent().model_conversation().clone();
    assert_eq!(canonical.messages().len(), 4);
    assert_eq!(model_conversation.messages().len(), 2);
    let mut output = Vec::new();
    backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Request(Some(2))),
            &mut |event| output.push(event),
        )
        .unwrap();
    let [ReplOutput::Inspection(InterpreterInspection::Request(request))] = output.as_slice()
    else {
        panic!("the transformed request should load from its transcript turn");
    };
    let prompt = request.request.prompt();
    let [ConversationMessage::User(current)] = prompt.conversation().messages() else {
        panic!("drop-oldest should preserve exactly the current exchange at dispatch");
    };
    assert_eq!(current.content(), "second prompt");

    let outcome = backend
        .submit(
            InterpreterRequest::Command(InterpreterCommand::Fork(2)),
            &mut |_event| {},
        )
        .unwrap();
    assert_eq!(
        outcome,
        InterpreterOutcome::SessionChanged("fork-2".to_owned())
    );
    assert_eq!(backend.agent().conversation(), &canonical);
    assert_eq!(backend.agent().model_conversation(), &model_conversation);
    drop(backend);

    let connection = Connection::open(&store).unwrap();
    assert_eq!(
        object_schema_count(
            &connection,
            "ansi.context_transform",
            "ansi.context_transform.v2"
        ),
        1
    );
    let transforms = object_manifests(&connection, "ansi.context_transform");
    let [(manifest, links)] = transforms.as_slice() else {
        panic!("one automatic replacement should store one transform manifest");
    };
    let Some(fields) = manifest.as_object() else {
        panic!("context transform manifest should be an object");
    };
    assert_eq!(fields.len(), 6);
    let Some(transform_id) = manifest.get("id").and_then(serde_json::Value::as_str) else {
        panic!("context transform manifest should retain its id");
    };
    assert!(transform_id.starts_with("ctx:"));
    assert_eq!(
        manifest.get("producer").and_then(serde_json::Value::as_str),
        Some("PromptDropOldest")
    );
    assert_eq!(
        manifest.get("version").and_then(serde_json::Value::as_str),
        Some("v1")
    );
    assert_manifest_link(manifest, "source", links);
    assert_manifest_link(manifest, "replacement", links);
    assert_eq!(links.len(), 2);
    let parameters = manifest.get("parameters").unwrap();
    assert_eq!(
        parameters.get("max_tokens"),
        Some(&serde_json::json!(MAX_TOKENS))
    );
    let source_tokens = parameters
        .get("estimated_tokens_before")
        .and_then(serde_json::Value::as_u64)
        .unwrap();
    let replacement_tokens = parameters
        .get("estimated_tokens_after")
        .and_then(serde_json::Value::as_u64)
        .unwrap();
    assert!(source_tokens > u64::try_from(MAX_TOKENS).unwrap());
    assert!(replacement_tokens <= u64::try_from(MAX_TOKENS).unwrap());
    let source = manifest
        .get("source")
        .and_then(serde_json::Value::as_str)
        .unwrap();
    let replacement = manifest
        .get("replacement")
        .and_then(serde_json::Value::as_str)
        .unwrap();
    let derivations = derivation_manifests(&connection, "PromptDropOldest:v1");
    let [derivation] = derivations.as_slice() else {
        panic!("one automatic replacement should have one exact derivation");
    };
    assert_eq!(
        derivation.get("output").and_then(serde_json::Value::as_str),
        Some(replacement)
    );
    assert_eq!(derivation.get("inputs"), Some(&serde_json::json!([source])));
    assert_eq!(derivation.get("params"), Some(parameters));
    let second_turn_journal = session_journal_kinds(&connection, 1);
    let transform_position = event_kind_position(&second_turn_journal, "context_transformed");
    let attempt_position = event_kind_position(&second_turn_journal, "model_attempt_prepared");
    assert!(transform_position < attempt_position);
    drop(connection);

    assert_store_command(&workspace, &store, "verify");
    assert_store_command(&workspace, &store, "rebuild");
    assert_store_command(&workspace, &store, "verify");

    let resumed =
        agent_with_prompt_transform(&workspace, ScriptedModel::new(Vec::new()), transform);
    let resumed = Interpreter::new(resumed, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    assert_eq!(resumed.agent().conversation(), &canonical);
    assert_eq!(resumed.agent().model_conversation(), &model_conversation);
    assert!(resumed.agent().context_transforms().is_empty());
}

#[test]
fn sqlite_session_store_records_attempt_failure_derivations() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let initial = agent(&workspace, ScriptedModel::new(Vec::new()));
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();

    assert!(
        backend
            .submit(
                InterpreterRequest::Text("fail".to_owned()),
                &mut |_event| {}
            )
            .is_err()
    );
    drop(backend);

    let connection = Connection::open(store).unwrap();
    assert_eq!(object_kind_count(&connection, "ansi.model_request"), 1);
    assert_eq!(
        object_schema_count(&connection, "ansi.model_request", "ansi.model_request.v3"),
        1
    );
    assert_eq!(object_kind_count(&connection, "ansi.model_attempt"), 3);
    assert_eq!(object_kind_count(&connection, "ansi.model_failure"), 3);
    assert_eq!(
        object_schema_count(&connection, "ansi.model_attempt", "ansi.model_attempt.v3"),
        3
    );
    assert_eq!(object_link_count(&connection, "ansi.model_attempt"), 6);
    assert_eq!(
        object_links_to_kind_count(&connection, "ansi.model_attempt", "ansi.model_request"),
        3
    );
    assert_eq!(
        object_links_to_kind_count(&connection, "ansi.model_attempt", "ansi.action_domain"),
        3
    );
    assert_eq!(derivation_producer_count(&connection, "ModelFailure:v1"), 3);
    assert_eq!(derivation_input_count(&connection, "ModelFailure:v1"), 3);
    assert_eq!(
        derivation_inputs_from_kind_count(&connection, "ModelFailure:v1", "ansi.model_attempt"),
        3
    );
    assert_eq!(
        derivation_outputs_of_kind_count(&connection, "ModelFailure:v1", "ansi.model_failure"),
        3
    );
    assert_eq!(attempts_with_exactly_one_model_outcome(&connection), 3);
    assert_eq!(
        derivation_producer_count(&connection, "AssistantAcceptance:v1"),
        0
    );
    assert_eq!(object_kind_count(&connection, "ansi.model_invocation"), 0);
    assert_eq!(
        object_kind_count(&connection, "ansi.model_invocation_failure"),
        0
    );
    assert_eq!(
        object_kind_count(&connection, "ansi.provider_request_payload"),
        0
    );
    assert_eq!(object_kind_count(&connection, "ansi.coding_trace_event"), 0);
    assert_eq!(object_kind_count(&connection, "ansi.turn_trace"), 0);
    for (failure, _links) in object_manifests(&connection, "ansi.model_failure") {
        assert_eq!(
            failure.get("retryable"),
            Some(&serde_json::Value::Bool(true))
        );
    }
}

#[test]
fn sqlite_session_store_does_not_record_an_attempt_when_request_preparation_fails() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let initial = agent(&workspace, RejectingRequestModel);
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();

    assert!(
        backend
            .submit(
                InterpreterRequest::Text("fail before dispatch".to_owned()),
                &mut |_event| {}
            )
            .is_err()
    );
    drop(backend);

    let connection = Connection::open(store).unwrap();
    assert_eq!(object_kind_count(&connection, "ansi.model_request"), 0);
    assert_eq!(object_kind_count(&connection, "ansi.model_attempt"), 0);
    assert_eq!(object_kind_count(&connection, "ansi.model_failure"), 0);
    assert_eq!(derivation_producer_count(&connection, "ModelFailure:v1"), 0);
}

#[test]
fn sqlite_session_store_rejects_the_previous_format() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let initial = agent(&workspace, ScriptedModel::new(Vec::new()));
    let backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    drop(backend);

    let connection = Connection::open(&store).unwrap();
    connection
        .execute(
            "UPDATE settings SET value = '4' WHERE key = 'ansi.session_store.version'",
            [],
        )
        .unwrap();
    drop(connection);

    let next = agent(&workspace, ScriptedModel::new(Vec::new()));
    let error = Interpreter::new(next, StepBudget::Unlimited)
        .with_session_store(&store)
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("unsupported SQLite session-store version 4; expected 6")
    );
}

#[test]
fn sqlite_session_store_records_exact_action_provenance() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let initial = agent(
        &workspace,
        ScriptedModel::new(vec![
            AssistantMessage::new(
                "",
                vec![ToolCall::new(
                    "call_1",
                    "bash",
                    r#"{"command":"printf hello"}"#,
                )],
            ),
            AssistantMessage::text("done"),
        ]),
    );
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(
            InterpreterRequest::Text("run it".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    drop(backend);

    let connection = Connection::open(store).unwrap();
    assert_exact_derivation_edges(
        &connection,
        "AssistantAcceptance:v1",
        "ansi.conversation_message",
        "ansi.model_output",
        2,
    );
    assert_exact_derivation_edges(
        &connection,
        "ToolCallProjection:v1",
        "ansi.tool_call",
        "ansi.conversation_message",
        1,
    );
    assert_exact_derivation_edges(
        &connection,
        "ToolResultProjection:v1",
        "ansi.conversation_message",
        "ansi.tool_call",
        1,
    );
    assert_exact_derivation_edges(
        &connection,
        "ToolLowering:v1",
        "ansi.action",
        "ansi.tool_call",
        1,
    );
    assert_exact_derivation_edges(
        &connection,
        "WorldObservation:v1",
        "ansi.observation",
        "ansi.action",
        2,
    );
    let executions = object_manifests(&connection, "ansi.action_execution");
    let [(execution, links)] = executions.as_slice() else {
        panic!("one lowered action should produce one action execution");
    };
    let Some(attempt_id) = execution
        .get("attempt_id")
        .and_then(serde_json::Value::as_str)
    else {
        panic!("an action execution should identify its model attempt");
    };
    let attempts = object_manifests(&connection, "ansi.model_attempt");
    let mut has_attempt = false;
    for (attempt, _links) in &attempts {
        if attempt.get("id").and_then(serde_json::Value::as_str) == Some(attempt_id) {
            has_attempt = true;
            break;
        }
    }
    assert!(has_attempt);
    assert_eq!(
        execution
            .get("tool_call_id")
            .and_then(serde_json::Value::as_str),
        Some("call_1")
    );
    let calls = object_manifests(&connection, "ansi.tool_call");
    let mut has_call = false;
    for (call, _links) in &calls {
        if call.get("id").and_then(serde_json::Value::as_str) == Some("call_1") {
            has_call = true;
            break;
        }
    }
    assert!(has_call);
    assert_manifest_link(execution, "action", links);
    let Some(observations) = execution
        .get("observations")
        .and_then(serde_json::Value::as_array)
    else {
        panic!("an action execution should identify its observations");
    };
    for observation in observations {
        let Some(observation) = observation.as_str() else {
            panic!("each action-execution observation should be an object ID");
        };
        assert!(contains_link(links, observation));
    }
    assert_eq!(object_kind_count(&connection, "ansi.effect_event"), 3);
    let checkpoints = connection
        .query_row(
            "SELECT COUNT(*) FROM refs WHERE name LIKE 'checkpoint/%'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(checkpoints, 0);
}

#[test]
fn stale_session_writer_cannot_advance_a_branch() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let first = agent(
        &workspace,
        ScriptedModel::new(vec![AssistantMessage::text("first")]),
    );
    let (second_model, second_requests) =
        ScriptedModel::capturing(vec![AssistantMessage::text("second")]);
    let second = agent(&workspace, second_model);
    let mut first = Interpreter::new(first, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    let mut second = Interpreter::new(second, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    first
        .submit(InterpreterRequest::Text("one".to_owned()), &mut |_event| {})
        .unwrap();
    let second_cursor = second.agent().session_event_cursor();
    let error = second
        .submit(InterpreterRequest::Text("two".to_owned()), &mut |_event| {})
        .unwrap_err();
    assert!(error.to_string().contains("moved concurrently"));
    assert!(
        second
            .agent()
            .session_events_since(second_cursor)
            .unwrap()
            .is_empty()
    );
    assert!(second_requests.lock().unwrap().is_empty());
    drop(first);
    drop(second);

    let connection = Connection::open(store).unwrap();
    let events = connection
        .query_row(
            "SELECT COUNT(*) FROM object_indexes WHERE namespace LIKE 'ansi.workspace.%.events'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(events, 1);
}

#[test]
fn distinct_session_writers_reserve_independent_event_ids_before_dispatch() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let first = agent(
        &workspace,
        ScriptedModel::new(vec![
            AssistantMessage::text("first"),
            AssistantMessage::text("first again"),
        ]),
    );
    let second = agent(
        &workspace,
        ScriptedModel::new(vec![AssistantMessage::text("second")]),
    );
    let mut first = Interpreter::new(first, StepBudget::Unlimited).with_fresh_session_store(&store);
    let mut second =
        Interpreter::new(second, StepBudget::Unlimited).with_fresh_session_store(&store);
    first
        .submit(InterpreterRequest::Text("one".to_owned()), &mut |_event| {})
        .unwrap();
    second
        .submit(InterpreterRequest::Text("two".to_owned()), &mut |_event| {})
        .unwrap();

    first
        .submit(
            InterpreterRequest::Text("three".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    drop(first);
    drop(second);
    let connection = Connection::open(store).unwrap();
    let events = connection
        .query_row(
            "SELECT COUNT(*) FROM object_indexes WHERE namespace LIKE 'ansi.workspace.%.events'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(events, 3);
}

#[test]
fn session_store_rejects_corrupt_reachable_objects() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let initial = agent(
        &workspace,
        ScriptedModel::new(vec![AssistantMessage::text("first")]),
    );
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(InterpreterRequest::Text("one".to_owned()), &mut |_event| {})
        .unwrap();
    drop(backend);

    let connection = Connection::open(&store).unwrap();
    let event_id = connection
        .query_row(
            "SELECT object_id FROM object_indexes WHERE namespace LIKE 'ansi.workspace.%.events'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    connection
        .execute(
            "UPDATE objects SET object_json = x'7b7d' WHERE id = ?1",
            [&event_id],
        )
        .unwrap();
    drop(connection);

    let resumed = agent(&workspace, ScriptedModel::new(Vec::new()));
    let error = Interpreter::new(resumed, StepBudget::Unlimited)
        .with_session_store(&store)
        .err()
        .unwrap();
    assert!(error.to_string().contains("corrupt"));
}

#[test]
fn session_store_replays_manual_action_journal_events() {
    let root = TempDir::new().unwrap();
    let store = root.path().join("state/session-events.sqlite");
    let initial = agent(
        root.path(),
        ScriptedModel::new(vec![
            AssistantMessage::text("first"),
            AssistantMessage::text("second"),
        ]),
    );
    let mut backend = Interpreter::new(initial, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(InterpreterRequest::Text("one".to_owned()), &mut |_event| {})
        .unwrap();
    backend
        .submit(InterpreterRequest::Text("two".to_owned()), &mut |_event| {})
        .unwrap();
    backend
        .submit(
            InterpreterRequest::Shell(UserShellCommand::Captured(
                "printf 'manual result'".to_owned(),
            )),
            &mut |_event| {},
        )
        .unwrap();
    drop(backend);

    let resumed = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("continued")]),
    );
    let mut backend = Interpreter::new(resumed, StepBudget::Unlimited)
        .with_session_store(&store)
        .unwrap();

    assert_eq!(backend.next_turn(), 4);
    assert_eq!(backend.agent().conversation().messages().len(), 5);
    let ConversationMessage::User(shell_context) = &backend.agent().conversation().messages()[4]
    else {
        panic!("the replayed manual action should remain model-visible");
    };
    assert!(shell_context.content().contains("manual result"));

    backend
        .submit(
            InterpreterRequest::Text("continue from that".to_owned()),
            &mut |_event| {},
        )
        .unwrap();
    assert_eq!(backend.agent().conversation().messages().len(), 7);
}

fn object_kind_count(connection: &Connection, kind: &str) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*) FROM objects WHERE kind = ?1",
            [kind],
            |row| row.get(0),
        )
        .unwrap()
}

fn object_schema_count(connection: &Connection, kind: &str, schema: &str) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*) FROM objects WHERE kind = ?1 AND schema = ?2",
            [kind, schema],
            |row| row.get(0),
        )
        .unwrap()
}

fn derivation_producer_count(connection: &Connection, producer: &str) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*) FROM derivations WHERE producer = ?1",
            [producer],
            |row| row.get(0),
        )
        .unwrap()
}

fn derivation_input_count(connection: &Connection, producer: &str) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*)
             FROM derivations
             JOIN derivation_inputs ON derivation_inputs.derivation_id = derivations.id
             WHERE derivations.producer = ?1",
            [producer],
            |row| row.get(0),
        )
        .unwrap()
}

fn derivation_inputs_from_kind_count(
    connection: &Connection,
    producer: &str,
    input_kind: &str,
) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*)
             FROM derivations
             JOIN derivation_inputs ON derivation_inputs.derivation_id = derivations.id
             JOIN objects ON objects.id = derivation_inputs.input_id
             WHERE derivations.producer = ?1 AND objects.kind = ?2",
            [producer, input_kind],
            |row| row.get(0),
        )
        .unwrap()
}

fn derivation_outputs_of_kind_count(
    connection: &Connection,
    producer: &str,
    output_kind: &str,
) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*)
             FROM derivations
             JOIN objects ON objects.id = derivations.output_id
             WHERE derivations.producer = ?1 AND objects.kind = ?2",
            [producer, output_kind],
            |row| row.get(0),
        )
        .unwrap()
}

fn attempts_with_exactly_one_model_outcome(connection: &Connection) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*)
             FROM (
                 SELECT derivation_inputs.input_id
                 FROM derivations
                 JOIN derivation_inputs
                   ON derivation_inputs.derivation_id = derivations.id
                 JOIN objects ON objects.id = derivation_inputs.input_id
                 WHERE derivations.producer IN ('ProviderGeneration:v1', 'ModelFailure:v1')
                   AND objects.kind = 'ansi.model_attempt'
                 GROUP BY derivation_inputs.input_id
                 HAVING COUNT(*) = 1
             )",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn assert_exact_derivation_edges(
    connection: &Connection,
    producer: &str,
    output_kind: &str,
    input_kind: &str,
    expected: i64,
) {
    assert_eq!(derivation_producer_count(connection, producer), expected);
    assert_eq!(derivation_input_count(connection, producer), expected);
    assert_eq!(
        derivation_outputs_of_kind_count(connection, producer, output_kind),
        expected
    );
    assert_eq!(
        derivation_inputs_from_kind_count(connection, producer, input_kind),
        expected
    );
}

fn object_manifests(connection: &Connection, kind: &str) -> Vec<(serde_json::Value, Vec<String>)> {
    let mut statement = connection
        .prepare("SELECT object_json FROM objects WHERE kind = ?1 ORDER BY id")
        .unwrap();
    let rows = statement
        .query_map([kind], |row| row.get::<_, Vec<u8>>(0))
        .unwrap();
    let mut manifests = Vec::new();
    for row in rows {
        manifests.push(decode_stored_object(&row.unwrap()));
    }
    manifests
}

fn object_manifest(connection: &Connection, id: &str) -> serde_json::Value {
    let object = connection
        .query_row(
            "SELECT object_json FROM objects WHERE id = ?1",
            [id],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .unwrap();
    decode_stored_object(&object).0
}

fn decode_stored_object(object: &[u8]) -> (serde_json::Value, Vec<String>) {
    let object: serde_json::Value = serde_json::from_slice(object).unwrap();
    let Some(links) = object.get("links").and_then(serde_json::Value::as_array) else {
        panic!("stored object should contain links");
    };
    let mut object_links = Vec::new();
    for link in links {
        let Some(link) = link.as_str() else {
            panic!("stored object links should be object IDs");
        };
        object_links.push(link.to_owned());
    }
    let Some(content) = object
        .get("data")
        .and_then(|data| data.get("content"))
        .and_then(serde_json::Value::as_str)
    else {
        panic!("stored object should contain canonical CBOR data");
    };
    let content = base64::engine::general_purpose::STANDARD
        .decode(content)
        .unwrap();
    let manifest = ciborium::from_reader(content.as_slice()).unwrap();
    (manifest, object_links)
}

fn derivation_manifests(connection: &Connection, producer: &str) -> Vec<serde_json::Value> {
    let mut statement = connection
        .prepare("SELECT derivation_json FROM derivations WHERE producer = ?1 ORDER BY id")
        .unwrap();
    let rows = statement
        .query_map([producer], |row| row.get::<_, Vec<u8>>(0))
        .unwrap();
    let mut derivations = Vec::new();
    for row in rows {
        derivations.push(serde_json::from_slice(&row.unwrap()).unwrap());
    }
    derivations
}

fn session_journal_kinds(connection: &Connection, event_position: usize) -> Vec<String> {
    let event_position = i64::try_from(event_position).unwrap();
    let event = connection
        .query_row(
            "SELECT objects.object_json
             FROM object_indexes
             JOIN objects ON objects.id = object_indexes.object_id
             WHERE object_indexes.namespace LIKE 'ansi.workspace.%.events'
               AND object_indexes.position = ?1",
            [event_position],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .unwrap();
    let event = decode_stored_object(&event).0;
    let Some(journal) = event.get("journal").and_then(serde_json::Value::as_array) else {
        panic!("session event should link its ordered agent journal");
    };
    let mut kinds = Vec::new();
    for id in journal {
        let Some(id) = id.as_str() else {
            panic!("journal entries should be object IDs");
        };
        let event = object_manifest(connection, id);
        let Some(kind) = event.get("kind").and_then(serde_json::Value::as_str) else {
            panic!("agent journal entries should have an event kind");
        };
        kinds.push(kind.to_owned());
    }
    kinds
}

fn event_kind_position(kinds: &[String], expected: &str) -> usize {
    for (position, kind) in kinds.iter().enumerate() {
        if kind == expected {
            return position;
        }
    }
    panic!("agent journal has no {expected} event");
}

fn assert_store_command(workspace: &std::path::Path, store: &std::path::Path, command: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_ansi"))
        .current_dir(workspace)
        .arg("store")
        .arg("--session-store")
        .arg(store)
        .arg("--json")
        .arg(command)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "store {command} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_manifest_link(manifest: &serde_json::Value, field: &str, links: &[String]) {
    let Some(id) = manifest.get(field).and_then(serde_json::Value::as_str) else {
        panic!("manifest field {field} should be one object ID");
    };
    assert!(contains_link(links, id));
}

fn contains_link(links: &[String], id: &str) -> bool {
    for link in links {
        if link == id {
            return true;
        }
    }
    false
}

fn object_link_count(connection: &Connection, source_kind: &str) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*)
             FROM objects AS source
             CROSS JOIN json_each(CAST(source.object_json AS TEXT), '$.links') AS link
             WHERE source.kind = ?1",
            [source_kind],
            |row| row.get(0),
        )
        .unwrap()
}

fn object_links_to_kind_count(
    connection: &Connection,
    source_kind: &str,
    target_kind: &str,
) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*)
             FROM objects AS source
             CROSS JOIN json_each(CAST(source.object_json AS TEXT), '$.links') AS link
             JOIN objects AS target ON target.id = link.value
             WHERE source.kind = ?1 AND target.kind = ?2",
            [source_kind, target_kind],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn unlimited_step_budget_can_exceed_the_former_default() {
    let root = TempDir::new().unwrap();
    let mut messages = Vec::new();
    for step in 1..=21 {
        messages.push(AssistantMessage::new(
            "",
            vec![ToolCall::new(
                format!("call_{step}"),
                "bash",
                r#"{"command":"printf step"}"#,
            )],
        ));
    }
    messages.push(AssistantMessage::text("Finished."));
    let mut backend = backend(&root, ScriptedModel::new(messages));
    let mut output = Vec::new();

    backend
        .submit(
            InterpreterRequest::Text("keep going".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();

    assert!(output.contains(&ReplOutput::AssistantText("Finished.".to_owned())));
}

#[test]
fn step_limit_returns_to_a_state_that_accepts_another_prompt() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(vec![
        AssistantMessage::new(
            "",
            vec![ToolCall::new(
                "call_1",
                "bash",
                r#"{"command":"printf first"}"#,
            )],
        ),
        AssistantMessage::text("Recovered."),
    ]);
    let harness = Harness::builtin().unwrap();
    let session = harness.session(root.path(), None).unwrap();
    let agent = session.into_interactive_agent(model);
    let mut backend = Interpreter::new(agent, StepBudget::Limited(NonZeroUsize::new(1).unwrap()));

    assert!(
        backend
            .submit(
                InterpreterRequest::Text("first".to_owned()),
                &mut |_event| {}
            )
            .is_err()
    );
    let mut output = Vec::new();
    backend
        .submit(
            InterpreterRequest::Text("continue".to_owned()),
            &mut |event| output.push(event),
        )
        .unwrap();

    assert_eq!(
        durable_output(&output),
        vec![ReplOutput::AssistantText("Recovered.".to_owned())]
    );
}
