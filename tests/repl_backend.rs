use std::collections::VecDeque;
use std::num::NonZeroUsize;

use ansi::Harness;
use ansi::provider::conversation::{AssistantMessage, Conversation, ToolCall};
use ansi::provider::model::{
    ConversationModel, ConversationModelOutput, ModelError, ModelEvent, ModelEventSink,
    ModelToolDefinition,
};
use ansi::repl::{
    AnsiAgentBackend, BackendAction, MagicCommand, ReplBackend, ReplInput, ReplOutput,
};
use tempfile::TempDir;

struct ScriptedModel {
    output: VecDeque<ConversationModelOutput>,
    stream: bool,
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
        }
    }

    fn streaming(message: AssistantMessage) -> Self {
        let mut model = Self::new(vec![message]);
        model.stream = true;
        model
    }

    fn next(&mut self) -> Result<ConversationModelOutput, ModelError> {
        let Some(output) = self.output.pop_front() else {
            return Err(ModelError::InvalidResponse {
                message: "script exhausted".to_owned(),
            });
        };
        Ok(output)
    }
}

impl ConversationModel for ScriptedModel {
    fn generate_message(
        &mut self,
        _system_prompt: &str,
        _conversation: &Conversation,
        _tools: &[ModelToolDefinition],
    ) -> Result<ConversationModelOutput, ModelError> {
        self.next()
    }

    fn generate_message_streaming(
        &mut self,
        _system_prompt: &str,
        _conversation: &Conversation,
        _tools: &[ModelToolDefinition],
        sink: &mut dyn ModelEventSink,
    ) -> Result<ConversationModelOutput, ModelError> {
        let output = self.next()?;
        if self.stream {
            sink.emit(ModelEvent::AssistantTextDelta(
                output.message.content().to_owned(),
            ));
        }
        Ok(output)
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
        output,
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

    assert_eq!(
        output,
        vec![
            ReplOutput::ShellCommand("printf hello".to_owned()),
            ReplOutput::CommandOutput("hello".to_owned()),
            ReplOutput::AssistantText("Done.".to_owned()),
        ]
    );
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
        output,
        vec![ReplOutput::AssistantDelta("streamed".to_owned())]
    );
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
    let store = root.path().join("state/sessions.cbor");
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
    assert_eq!(output, vec![ReplOutput::AssistantText("second".to_owned())]);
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
        output,
        vec![ReplOutput::AssistantText("Recovered.".to_owned())]
    );
}
