//! Routes interpreter events to a person, a pipe, or a JSON-lines consumer.
//!
//! A pipe receives only the final assistant answer on stdout; everything the
//! agent did on the way is narrated on stderr through the plain renderer so
//! scripts can capture the answer without losing the trace.

use std::io::{self, IsTerminal, Write as _};

use serde_json::{Value, json};

use crate::interpreter::{
    ActivityKind, CommandOutcome, Interpreter, InterpreterActivity, InterpreterError,
    InterpreterEvent, InterpreterOutcome, InterpreterRequest, RecordedOutput, TurnOutcome,
};
use crate::provider::model::ConversationModel;
use crate::ui::line::{
    DetailHint, HumanTurnPresenter, OutputStyle, PresentationMode, ReplRenderer,
};

use super::CliError;

pub(super) enum CliOutput {
    Human(HumanTurnPresenter<io::Stdout>),
    Raw {
        trace: ReplRenderer<io::Stderr>,
        assistant: String,
    },
    Json,
}

impl CliOutput {
    pub(super) fn new(turn: u64, json: bool, hint: DetailHint) -> Self {
        if json {
            return Self::Json;
        }
        let stdout = io::stdout();
        if stdout.is_terminal() {
            let style = OutputStyle::detect(&stdout);
            return Self::Human(
                HumanTurnPresenter::new(stdout, turn, style).with_detail_hint(hint),
            );
        }
        Self::Raw {
            trace: ReplRenderer::new(io::stderr(), turn, OutputStyle::Plain),
            assistant: String::new(),
        }
    }

    pub(super) fn is_human(&self) -> bool {
        match self {
            Self::Human(_renderer) => true,
            Self::Raw {
                trace: _trace,
                assistant: _assistant,
            } => false,
            Self::Json => false,
        }
    }

    pub(super) fn begin_submission(&mut self, turn: u64, mode: PresentationMode) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.begin_submission(turn, mode),
            Self::Raw {
                trace,
                assistant: _assistant,
            } => trace.set_turn(turn),
            Self::Json => Ok(()),
        }
    }

    pub(super) fn render(&mut self, output: &InterpreterEvent) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.render(output),
            Self::Raw { trace, assistant } => render_raw(trace, assistant, output),
            Self::Json => {
                let output = serde_json::to_string(&json!({
                    "schema": "ansi.runtime_event.v1",
                    "event": runtime_output_value(output),
                }))
                .map_err(|error| io::Error::other(error.to_string()))?;
                let mut stdout = io::stdout().lock();
                writeln!(stdout, "{output}")?;
                stdout.flush()
            }
        }
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.flush(),
            Self::Raw { trace, assistant } => {
                trace.flush()?;
                let mut stdout = io::stdout().lock();
                stdout.write_all(assistant.as_bytes())?;
                if !assistant.is_empty() && !assistant.ends_with('\n') {
                    stdout.write_all(b"\n")?;
                }
                assistant.clear();
                stdout.flush()
            }
            Self::Json => io::stdout().flush(),
        }
    }

    pub(super) fn finish_turn(&mut self, completion: TurnOutcome) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.finish_turn(completion),
            Self::Raw {
                trace,
                assistant: _assistant,
            } => trace.flush(),
            Self::Json => io::stdout().flush(),
        }
    }
}

/// Keeps only the assistant text that follows the last tool activity.
///
/// Text the model emits before calling a tool is commentary on its way to the
/// answer, so any tool event discards what was accumulated so far.
fn render_raw(
    trace: &mut ReplRenderer<io::Stderr>,
    assistant: &mut String,
    output: &InterpreterEvent,
) -> io::Result<()> {
    match output {
        InterpreterEvent::AssistantText(text) => {
            assistant.clear();
            assistant.push_str(text);
            Ok(())
        }
        InterpreterEvent::AssistantDelta(text) => {
            assistant.push_str(text);
            Ok(())
        }
        InterpreterEvent::ShellCommand(_)
        | InterpreterEvent::FileEdited(_)
        | InterpreterEvent::ActionStarted(_)
        | InterpreterEvent::Status(_)
        | InterpreterEvent::Inspection(_) => {
            assistant.clear();
            trace.render(output)
        }
        InterpreterEvent::TurnStarted { turn: _, input: _ }
        | InterpreterEvent::ActionFinished(_)
        | InterpreterEvent::TurnFinished {
            turn: _,
            outcome: _,
            steps: _,
            elapsed_millis: _,
        }
        | InterpreterEvent::CommandResult(_)
        | InterpreterEvent::Activity(_)
        | InterpreterEvent::ActivityFinished(_)
        | InterpreterEvent::Notice(_)
        | InterpreterEvent::Error(_) => trace.render(output),
    }
}

/// Submits one request and renders everything it produces.
///
/// The interpreter returns a failed turn's error rather than emitting it, so
/// the closing `TurnFinished` event is held back until that error has been
/// rendered; a consumer of the stream then sees the failure before the
/// outcome that classifies it.
pub(super) fn submit_interpreter_request<M>(
    backend: &mut Interpreter<M>,
    request: InterpreterRequest,
    turn: Option<u64>,
    fallback_turn: u64,
    output: &mut CliOutput,
) -> Result<Result<InterpreterOutcome, InterpreterError>, CliError>
where
    M: ConversationModel,
{
    let mode = presentation_mode(&request);
    output.begin_submission(turn.unwrap_or(fallback_turn), mode)?;
    let mut render_error = None;
    let mut finished = None;
    let mut emit = |event| {
        if render_error.is_some() {
            return;
        }
        if let InterpreterEvent::TurnFinished {
            turn: _turn,
            outcome: _outcome,
            steps: _steps,
            elapsed_millis: _elapsed_millis,
        } = &event
        {
            finished = Some(event);
            return;
        }
        if let Err(error) = output.render(&event) {
            render_error = Some(error);
        }
    };
    let action = backend.submit(request, &mut emit);
    if let Some(error) = render_error {
        return Err(error.into());
    }
    if let Err(error) = &action {
        output.render(&InterpreterEvent::Error(error.to_string()))?;
    }
    if let Some(finished) = finished {
        output.render(&finished)?;
    }
    output.finish_turn(turn_outcome(&action))?;
    Ok(action)
}

fn presentation_mode(request: &InterpreterRequest) -> PresentationMode {
    match request {
        InterpreterRequest::Text(_text) => PresentationMode::CompactAgentTurn,
        InterpreterRequest::Shell(_command) => PresentationMode::Detailed,
        InterpreterRequest::Command(_command) => PresentationMode::Detailed,
    }
}

fn turn_outcome(action: &Result<InterpreterOutcome, InterpreterError>) -> TurnOutcome {
    match action {
        Ok(_outcome) => TurnOutcome::Succeeded,
        Err(error) => error.turn_outcome(),
    }
}

pub(super) fn runtime_output_value(output: &InterpreterEvent) -> Value {
    match output {
        InterpreterEvent::TurnStarted { turn, input } => {
            json!({"kind": "turn_started", "turn": turn, "input": input})
        }
        InterpreterEvent::ActionFinished(summary) => {
            json!({"kind": "action_finished", "action": summary})
        }
        InterpreterEvent::TurnFinished {
            turn,
            outcome,
            steps,
            elapsed_millis,
        } => json!({
            "kind": "turn_finished",
            "turn": turn,
            "outcome": outcome,
            "steps": steps,
            "elapsed_millis": elapsed_millis,
        }),
        InterpreterEvent::AssistantText(text) => json!({"kind": "assistant_text", "text": text}),
        InterpreterEvent::AssistantDelta(text) => json!({"kind": "assistant_delta", "text": text}),
        InterpreterEvent::ShellCommand(command) => {
            json!({"kind": "shell_command", "command": command})
        }
        InterpreterEvent::CommandResult(result) => json!({
            "kind": "command_result",
            "outcome": command_outcome_name(result.outcome),
            "exit_code": result.exit_code,
            "duration_millis": result.duration_millis,
            "captured_lines": result.captured_lines,
            "capture_truncated": result.capture_truncated,
            "excerpt": result.excerpt,
        }),
        InterpreterEvent::Activity(activity) => activity_value("activity", activity),
        InterpreterEvent::ActivityFinished(activity) => {
            activity_value("activity_finished", activity)
        }
        InterpreterEvent::FileEdited(path) => json!({"kind": "file_edited", "path": path}),
        InterpreterEvent::ActionStarted(summary) => {
            json!({"kind": "action_started", "action": summary})
        }
        InterpreterEvent::Status(status) => json!({"kind": "status", "message": status}),
        InterpreterEvent::Inspection(inspection) => {
            json!({"kind": "inspection", "inspection": inspection})
        }
        InterpreterEvent::Notice(notice) => json!({"kind": "notice", "message": notice}),
        InterpreterEvent::Error(error) => json!({"kind": "error", "message": error}),
    }
}

pub(super) fn recorded_output_value(output: &RecordedOutput) -> Value {
    let output = InterpreterEvent::from(output.clone());
    runtime_output_value(&output)
}

fn activity_value(kind: &str, activity: &InterpreterActivity) -> Value {
    let (activity_kind, attempt) = match activity.kind {
        ActivityKind::Thinking { attempt } => ("thinking", Some(attempt)),
        ActivityKind::Running => ("running", None),
    };
    json!({
        "kind": kind,
        "activity": activity_kind,
        "attempt": attempt,
        "elapsed_millis": activity.elapsed_millis,
    })
}

const fn command_outcome_name(outcome: CommandOutcome) -> &'static str {
    match outcome {
        CommandOutcome::Succeeded => "succeeded",
        CommandOutcome::Failed => "failed",
        CommandOutcome::TimedOut => "timed_out",
        CommandOutcome::Signalled => "signalled",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        PresentationMode, TurnOutcome, presentation_mode, runtime_output_value, turn_outcome,
    };
    use crate::interpreter::{
        ActionSummary, InterpreterCommand, InterpreterError, InterpreterEvent, InterpreterOutcome,
        InterpreterRequest, ShellInput,
    };
    use crate::provider::model::ModelError;
    use crate::runtime::agent::CodingAgentError;

    #[test]
    fn turn_and_action_boundaries_have_stable_json_kinds() {
        assert_eq!(
            runtime_output_value(&InterpreterEvent::TurnStarted {
                turn: 3,
                input: String::from("!!cargo test"),
            }),
            json!({"kind": "turn_started", "turn": 3, "input": "!!cargo test"})
        );
        assert_eq!(
            runtime_output_value(&InterpreterEvent::ActionFinished(ActionSummary::Read {
                path: String::from("src/main.rs"),
            })),
            json!({"kind": "action_finished", "action": {"kind": "read", "path": "src/main.rs"}})
        );
        assert_eq!(
            runtime_output_value(&InterpreterEvent::TurnFinished {
                turn: 3,
                outcome: TurnOutcome::Cancelled,
                steps: 2,
                elapsed_millis: 40,
            }),
            json!({
                "kind": "turn_finished",
                "turn": 3,
                "outcome": "cancelled",
                "steps": 2,
                "elapsed_millis": 40,
            })
        );
    }

    #[test]
    fn only_agent_text_uses_compact_presentation() {
        assert_eq!(
            presentation_mode(&InterpreterRequest::Text(String::from("fix it"))),
            PresentationMode::CompactAgentTurn
        );
        assert_eq!(
            presentation_mode(&InterpreterRequest::Shell(ShellInput::Captured(
                String::from("cargo test")
            ))),
            PresentationMode::Detailed
        );
        assert_eq!(
            presentation_mode(&InterpreterRequest::Command(InterpreterCommand::Show(1))),
            PresentationMode::Detailed
        );
    }

    #[test]
    fn completion_distinguishes_success_failure_and_cancellation() {
        assert_eq!(
            turn_outcome(&Ok(InterpreterOutcome::Continue)),
            TurnOutcome::Succeeded
        );
        assert_eq!(
            turn_outcome(&Err(InterpreterError::StepLimit { limit: 1 })),
            TurnOutcome::Failed
        );
        assert_eq!(
            turn_outcome(&Err(InterpreterError::Agent(CodingAgentError::Model(
                ModelError::Cancelled,
            )))),
            TurnOutcome::Cancelled
        );
    }
}
