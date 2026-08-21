use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::thread;
use std::time::Duration;

use ansi::Harness;
use ansi::provider::conversation::{AssistantMessage, Conversation, ConversationMessage, ToolCall};
use ansi::provider::model::{
    CancellationToken, ConversationModel, ConversationModelOutput, ModelError, ModelEvent,
    ModelEventSink, ModelGeneration, ModelRequestMode, ModelToolDefinition,
};
use ansi::repl::{
    ActivityKind, AnsiAgentBackend, BackendAction, CommandOutcome, MagicCommand, ReplActivity,
    ReplBackend, ReplInput, ReplOutput, UserShellCommand,
};
use ansi::runtime::agent::{
    CodingAgentDelta, CodingAgentSnapshot, UserActionTrace, UserShellInvocation,
};
use ansi::semantic::action::{Action, Bash};
use ansi::semantic::observation::Observation;
use rusqlite::Connection;
use serde::Serialize;
use tempfile::TempDir;

struct ScriptedModel {
    output: VecDeque<ConversationModelOutput>,
    stream: bool,
    delay: Duration,
}

impl ScriptedModel {
    fn new(messages: Vec<AssistantMessage>) -> Self {
        let mut output = VecDeque::new();
        for message in messages {
            output.push_back(ConversationModelOutput {
                message,
                usage: None,
                timing: None,
            });
        }
        Self {
            output,
            stream: false,
            delay: Duration::ZERO,
        }
    }

    fn streaming(message: AssistantMessage) -> Self {
        let mut model = Self::new(vec![message]);
        model.stream = true;
        model
    }

    fn delayed(message: AssistantMessage, delay: Duration) -> Self {
        let mut model = Self::new(vec![message]);
        model.delay = delay;
        model
    }

    fn next(&mut self) -> Result<ConversationModelOutput, ModelError> {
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
    fn generate<'a>(
        &'a mut self,
        _system_prompt: &'a str,
        _conversation: &'a Conversation,
        _tools: &'a [ModelToolDefinition],
        _mode: ModelRequestMode,
        events: &'a mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let output = self.next()?;
            if self.stream {
                events.emit(ModelEvent::AssistantTextDelta(
                    output.message.content().to_owned(),
                ));
            }
            Ok(output)
        })
    }
}

fn backend(
    root: &TempDir,
    model: ScriptedModel,
) -> AnsiAgentBackend<ScriptedModel, ansi::SessionEnvironment> {
    let harness = Harness::builtin().unwrap();
    let session = harness.session(root.path(), None).unwrap();
    let agent = session.into_interactive_agent(model);
    AnsiAgentBackend::new(agent, NonZeroUsize::new(10).unwrap())
}

fn agent(
    root: &std::path::Path,
    model: ScriptedModel,
) -> ansi::runtime::agent::CodingAgent<ScriptedModel, ansi::SessionEnvironment> {
    let harness = Harness::builtin().unwrap();
    let session = harness.session(root, None).unwrap();
    session.into_interactive_agent(model)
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
            .submit(ReplInput::Text("one".to_owned()), &mut |event| {
                output.push(event)
            })
            .unwrap(),
        BackendAction::Continue
    );
    assert_eq!(
        backend
            .submit(ReplInput::Text("two".to_owned()), &mut |event| {
                output.push(event)
            })
            .unwrap(),
        BackendAction::Continue
    );
    assert_eq!(
        durable_output(&output),
        vec![
            ReplOutput::AssistantText("First.".to_owned()),
            ReplOutput::AssistantText("Second.".to_owned()),
        ]
    );
    assert_eq!(backend.agent().conversation().messages().len(), 4);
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
        .submit(ReplInput::Text("run it".to_owned()), &mut |event| {
            output.push(event)
        })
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
            ReplInput::Shell(UserShellCommand::Captured(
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
            ReplInput::Text("Fix that failure".to_owned()),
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
            ReplInput::Shell(UserShellCommand::Inherited(UserShellInvocation::Command(
                "printf live".to_owned(),
            ))),
            &mut |_event| {},
        )
        .unwrap_err();

    assert!(error.to_string().contains("use `!!command`"));
    assert_eq!(backend.next_turn(), 1);
}

#[test]
fn user_action_trace_accepts_the_version_two_struct_encoding() {
    #[derive(Serialize)]
    struct LegacyUserActionTrace {
        action: Action,
        observations: Vec<Observation>,
        context_message_index: usize,
    }

    let legacy = LegacyUserActionTrace {
        action: Action::Bash(Bash {
            command: "cargo test".to_owned(),
            timeout_millis: None,
        }),
        observations: Vec::new(),
        context_message_index: 3,
    };
    let encoded = serde_cbor::to_vec(&legacy).unwrap();
    let trace: UserActionTrace = serde_cbor::from_slice(&encoded).unwrap();

    let UserActionTrace::Semantic {
        action,
        observations,
        context_message_index,
    } = trace
    else {
        panic!("legacy user actions should decode as semantic actions");
    };
    assert_eq!(action, legacy.action);
    assert_eq!(observations, legacy.observations);
    assert_eq!(context_message_index, legacy.context_message_index);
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
            ReplInput::Shell(UserShellCommand::Captured(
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
        .submit(ReplInput::Text("answer".to_owned()), &mut |event| {
            output.push(event)
        })
        .unwrap();

    assert_eq!(
        durable_output(&output),
        vec![ReplOutput::AssistantDelta("streamed".to_owned())]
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
        .submit(ReplInput::Text("wait".to_owned()), &mut |event| {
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
            ReplInput::Shell(UserShellCommand::Captured(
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
            ReplInput::Shell(UserShellCommand::Captured(command.to_owned())),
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
        .submit(ReplInput::Magic(MagicCommand::Output(1)), &mut |event| {
            output.push(event)
        })
        .unwrap();
    let [ReplOutput::Notice(output)] = output.as_slice() else {
        panic!("full output should render as one inspection notice");
    };
    assert!(output.contains("out1"));
    assert!(output.contains("err1"));
    assert!(output.contains(command));
    assert!(output.contains("failed · exit 2"));
}

#[test]
fn history_and_show_use_recorded_repl_turns() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(vec![AssistantMessage::text("answer")]);
    let mut backend = backend(&root, model);
    backend
        .submit(ReplInput::Text("question".to_owned()), &mut |_event| {})
        .unwrap();
    let mut output = Vec::new();

    backend
        .submit(ReplInput::Magic(MagicCommand::History), &mut |event| {
            output.push(event)
        })
        .unwrap();
    backend
        .submit(ReplInput::Magic(MagicCommand::Show(1)), &mut |event| {
            output.push(event)
        })
        .unwrap();

    assert_eq!(output[0], ReplOutput::Notice("1  question".to_owned()));
    assert_eq!(output[1], ReplOutput::Notice("1 │ question".to_owned()));
    assert_eq!(output[2], ReplOutput::AssistantText("answer".to_owned()));
}

#[test]
fn diff_is_transient_and_does_not_consume_a_numbered_turn() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(Vec::new());
    let mut backend = backend(&root, model);
    let conversation = backend.agent().conversation().clone();

    backend
        .submit(ReplInput::Magic(MagicCommand::Diff), &mut |_event| {})
        .unwrap();

    assert_eq!(backend.next_turn(), 1);
    assert_eq!(backend.agent().conversation(), &conversation);
    let mut output = Vec::new();
    backend
        .submit(ReplInput::Magic(MagicCommand::History), &mut |event| {
            output.push(event)
        })
        .unwrap();
    assert_eq!(
        output,
        vec![ReplOutput::Notice("no submitted turns".to_owned())]
    );
}

#[test]
fn diff_is_persisted_as_an_unnumbered_session_event() {
    let root = TempDir::new().unwrap();
    let store = root.path().join("state/diff-events.sqlite");
    let initial = agent(root.path(), ScriptedModel::new(Vec::new()));
    let mut backend = AnsiAgentBackend::new(initial, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();

    backend
        .submit(ReplInput::Magic(MagicCommand::Diff), &mut |_event| {})
        .unwrap();

    assert_eq!(backend.next_turn(), 1);
    drop(backend);
    let connection = Connection::open(store).unwrap();
    let events = connection
        .query_row(
            "SELECT COUNT(*) FROM object_indexes WHERE namespace = 'ansi.session.events'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(events, 1);
}

#[test]
fn context_renders_the_next_provider_request_prefix() {
    let root = TempDir::new().unwrap();
    let model = ScriptedModel::new(Vec::new());
    let mut backend = backend(&root, model);
    let mut output = Vec::new();
    let snapshot = backend.agent().snapshot();

    backend
        .submit(ReplInput::Magic(MagicCommand::Context), &mut |event| {
            output.push(event)
        })
        .unwrap();

    let [ReplOutput::Notice(context)] = output.as_slice() else {
        panic!("context should render one notice");
    };
    assert!(context.contains("system prompt:"));
    assert!(context.contains("messages:"));
    assert!(context.contains("tool definitions:"));
    assert!(context.contains("action contract:"));
    assert!(context.contains("estimated input tokens:"));
    assert_eq!(backend.next_turn(), 1);
    assert_eq!(backend.agent().snapshot(), snapshot);
}

#[test]
fn fork_and_switch_restore_named_conversation_snapshots() {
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
    let mut backend = AnsiAgentBackend::with_session_factory(
        initial,
        NonZeroUsize::new(10).unwrap(),
        move || {
            let Some(script) = scripts.pop_front() else {
                return Err("session script exhausted".to_owned());
            };
            Ok(agent(&path, ScriptedModel::new(script)))
        },
    );
    backend
        .submit(ReplInput::Text("first prompt".to_owned()), &mut |_event| {})
        .unwrap();
    let mut output = Vec::new();

    let action = backend
        .submit(ReplInput::Magic(MagicCommand::Fork(1)), &mut |event| {
            output.push(event)
        })
        .unwrap();
    assert_eq!(action, BackendAction::SessionChanged("fork-1".to_owned()));
    assert!(output.contains(&ReplOutput::Notice(
        "forked context from turn 1 as fork-1 · workspace shared".to_owned()
    )));
    backend
        .submit(ReplInput::Text("fork prompt".to_owned()), &mut |event| {
            output.push(event)
        })
        .unwrap();
    let action = backend
        .submit(
            ReplInput::Magic(MagicCommand::Switch("main".to_owned())),
            &mut |event| output.push(event),
        )
        .unwrap();
    assert_eq!(action, BackendAction::SessionChanged("main".to_owned()));
    backend
        .submit(ReplInput::Text("main prompt".to_owned()), &mut |event| {
            output.push(event)
        })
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
    let mut backend = AnsiAgentBackend::new(initial, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(ReplInput::Text("first prompt".to_owned()), &mut |_event| {})
        .unwrap();
    drop(backend);

    let resumed = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("second")]),
    );
    let mut backend = AnsiAgentBackend::new(resumed, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();

    assert_eq!(backend.next_turn(), 2);
    assert_eq!(backend.agent().conversation().messages().len(), 2);
    let mut output = Vec::new();
    backend
        .submit(ReplInput::Text("second prompt".to_owned()), &mut |event| {
            output.push(event)
        })
        .unwrap();
    assert_eq!(
        durable_output(&output),
        vec![ReplOutput::AssistantText("second".to_owned())]
    );
}

#[test]
fn sqlite_session_store_deduplicates_components_and_records_prompt_provenance() {
    let root = TempDir::new().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = root.path().join("state/sessions.sqlite");
    let initial = agent(
        &workspace,
        ScriptedModel::new(vec![
            AssistantMessage::text("first"),
            AssistantMessage::text("second"),
        ]),
    );
    let mut backend = AnsiAgentBackend::new(initial, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(ReplInput::Text("one".to_owned()), &mut |_event| {})
        .unwrap();
    backend
        .submit(ReplInput::Text("two".to_owned()), &mut |_event| {})
        .unwrap();
    let expected_tools = i64::try_from(backend.agent().tool_definitions().len()).unwrap();
    drop(backend);

    let connection = Connection::open(store).unwrap();
    let contracts = object_kind_count(&connection, "ansi.action_contract");
    let tools = object_kind_count(&connection, "ansi.model_tool_definition");
    let requests = object_kind_count(&connection, "ansi.model_request");
    let request_options = object_kind_count(&connection, "ansi.model_request_options");
    let journal_events = object_kind_count(&connection, "ansi.agent_session_event");
    let legacy_deltas = object_kind_count(&connection, "ansi.agent_delta");
    let legacy_checkpoints = object_kind_count(&connection, "ansi.agent_checkpoint");
    let v2_events = connection
        .query_row(
            "SELECT COUNT(*) FROM objects WHERE kind = 'ansi.session_event' AND schema = 'ansi.session_event.v2'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    let responses = connection
        .query_row(
            "SELECT COUNT(*) FROM derivations WHERE producer = 'ModelResponse:v1'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(contracts, 1);
    assert_eq!(tools, expected_tools);
    assert_eq!(requests, 2);
    assert_eq!(request_options, 1);
    assert_eq!(responses, 2);
    assert!(journal_events > 0);
    assert_eq!(v2_events, 2);
    assert_eq!(legacy_deltas, 0);
    assert_eq!(legacy_checkpoints, 0);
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
    let mut backend = AnsiAgentBackend::new(initial, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(ReplInput::Text("run it".to_owned()), &mut |_event| {})
        .unwrap();
    drop(backend);

    let connection = Connection::open(store).unwrap();
    let lowering = derivation_producer_count(&connection, "ToolLowering:v1");
    let observations = derivation_producer_count(&connection, "WorldObservation:v1");
    assert_eq!(lowering, 1);
    assert_eq!(observations, 2);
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
    let second = agent(
        &workspace,
        ScriptedModel::new(vec![AssistantMessage::text("second")]),
    );
    let mut first = AnsiAgentBackend::new(first, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();
    let mut second = AnsiAgentBackend::new(second, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();
    first
        .submit(ReplInput::Text("one".to_owned()), &mut |_event| {})
        .unwrap();
    let error = second
        .submit(ReplInput::Text("two".to_owned()), &mut |_event| {})
        .unwrap_err();
    assert!(error.to_string().contains("moved concurrently"));
    drop(first);
    drop(second);

    let connection = Connection::open(store).unwrap();
    let events = connection
        .query_row(
            "SELECT COUNT(*) FROM object_indexes WHERE namespace = 'ansi.session.events'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(events, 1);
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
    let mut backend = AnsiAgentBackend::new(initial, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(ReplInput::Text("one".to_owned()), &mut |_event| {})
        .unwrap();
    drop(backend);

    let connection = Connection::open(&store).unwrap();
    let event_id = connection
        .query_row(
            "SELECT object_id FROM object_indexes WHERE namespace = 'ansi.session.events'",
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
    let error = AnsiAgentBackend::new(resumed, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .err()
        .unwrap();
    assert!(error.to_string().contains("corrupt"));
}

#[test]
fn version_two_cbor_store_is_imported_with_a_backup() {
    #[derive(Serialize)]
    struct LegacyStore {
        version: u32,
        log: LegacyLog,
    }

    #[derive(Serialize)]
    struct LegacyLog {
        events: Vec<LegacyEvent>,
        branches: std::collections::BTreeMap<String, Option<u64>>,
        active_branch: String,
    }

    #[derive(Serialize)]
    struct LegacyEvent {
        id: u64,
        parent: Option<u64>,
        turn: Option<u64>,
        input: LegacyInput,
        output: Vec<ReplOutput>,
        agent_delta: CodingAgentDelta,
        checkpoint: Option<CodingAgentSnapshot>,
    }

    #[derive(Serialize)]
    enum LegacyInput {
        Text(String),
    }

    let root = TempDir::new().unwrap();
    let store = root.path().join("state/legacy.cbor");
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    let mut source = agent(
        root.path(),
        ScriptedModel::new(vec![AssistantMessage::text("remembered")]),
    );
    let cursor = source.cursor();
    source.submit_user("remember this").unwrap();
    source.step().unwrap();
    let delta = source.delta_since(&cursor).unwrap();
    let checkpoint = source.snapshot();
    let legacy = LegacyStore {
        version: 2,
        log: LegacyLog {
            events: vec![LegacyEvent {
                id: 1,
                parent: None,
                turn: Some(1),
                input: LegacyInput::Text("remember this".to_owned()),
                output: vec![ReplOutput::AssistantText("remembered".to_owned())],
                agent_delta: delta,
                checkpoint: Some(checkpoint),
            }],
            branches: std::collections::BTreeMap::from([("main".to_owned(), Some(1))]),
            active_branch: "main".to_owned(),
        },
    };
    std::fs::write(&store, serde_cbor::to_vec(&legacy).unwrap()).unwrap();

    let initial = agent(root.path(), ScriptedModel::new(Vec::new()));
    let backend = AnsiAgentBackend::new(initial, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();
    assert_eq!(backend.next_turn(), 2);
    assert_eq!(backend.agent().conversation().messages().len(), 2);
    assert!(root.path().join("state/legacy.cbor.v2.cbor").exists());
    let bytes = std::fs::read(store).unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));

    drop(backend);
    let resumed = agent(root.path(), ScriptedModel::new(Vec::new()));
    let reopened = AnsiAgentBackend::new(resumed, NonZeroUsize::new(10).unwrap())
        .with_session_store(root.path().join("state/legacy.cbor"))
        .unwrap();
    assert_eq!(reopened.next_turn(), 2);
    assert_eq!(reopened.agent().conversation().messages().len(), 2);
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
    let mut backend = AnsiAgentBackend::new(initial, NonZeroUsize::new(10).unwrap())
        .with_session_store(&store)
        .unwrap();
    backend
        .submit(ReplInput::Text("one".to_owned()), &mut |_event| {})
        .unwrap();
    backend
        .submit(ReplInput::Text("two".to_owned()), &mut |_event| {})
        .unwrap();
    backend
        .submit(
            ReplInput::Shell(UserShellCommand::Captured(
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
    let mut backend = AnsiAgentBackend::new(resumed, NonZeroUsize::new(10).unwrap())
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
            ReplInput::Text("continue from that".to_owned()),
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

fn derivation_producer_count(connection: &Connection, producer: &str) -> i64 {
    connection
        .query_row(
            "SELECT COUNT(*) FROM derivations WHERE producer = ?1",
            [producer],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn turn_limit_returns_to_a_state_that_accepts_another_prompt() {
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
    let mut backend = AnsiAgentBackend::new(agent, NonZeroUsize::new(1).unwrap());

    assert!(
        backend
            .submit(ReplInput::Text("first".to_owned()), &mut |_event| {})
            .is_err()
    );
    let mut output = Vec::new();
    backend
        .submit(ReplInput::Text("continue".to_owned()), &mut |event| {
            output.push(event)
        })
        .unwrap();

    assert_eq!(
        durable_output(&output),
        vec![ReplOutput::AssistantText("Recovered.".to_owned())]
    );
}
