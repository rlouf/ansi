//! Routes interpreter events to a person, a pipe, or a JSON-lines consumer.
//!
//! A pipe receives only the final assistant answer on stdout; everything the
//! agent did on the way is narrated on stderr through the plain renderer so
//! scripts can capture the answer without losing the trace.

use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use crate::interpreter::{
    ActivityKind, CommandOutcome, InterpreterActivity, InterpreterError, InterpreterEvent,
    InterpreterOutcome, InterpreterRequest, SessionHost, TurnOutcome,
};
use crate::ui::terminal::{JobOutput, PipeOutput, ShellOutput, require_open_output};
use crate::ui::{DetailHint, HumanTurnPresenter, OutputStyle, PresentationMode};

use super::CliError;

pub(super) enum CliOutput {
    Human(HumanTurnPresenter<io::Stdout>),
    Shell(ShellOutput<io::Stderr, io::Stdout>),
    Job(ShellOutput<JobOutput<io::Stderr>, JobOutput<io::Stdout>>),
    Pipe(PipeOutput),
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
                HumanTurnPresenter::new(stdout, turn, style)
                    .with_terminal(&io::stdout(), Arc::default())
                    .with_detail_hint(hint),
            );
        }
        Self::Pipe(PipeOutput::new(turn, OutputStyle::Plain))
    }

    pub(super) fn shell(turn: u64, json: bool) -> Self {
        if json {
            return Self::Json;
        }
        let stdout = io::stdout();
        let stderr = io::stderr();
        let stdout_terminal = stdout.is_terminal();
        let stderr_terminal = stderr.is_terminal();
        let style = OutputStyle::detect(&stderr);
        Self::Shell(
            ShellOutput::new(
                stderr,
                stdout,
                turn,
                style,
                stdout_terminal,
                stderr_terminal,
            )
            .with_terminal(&io::stderr(), Arc::default()),
        )
    }

    pub(super) fn job(turn: u64, json: bool) -> Self {
        if json {
            return Self::Json;
        }
        let stdout = io::stdout();
        let stderr = io::stderr();
        let stdout_terminal = stdout.is_terminal();
        let stderr_terminal = stderr.is_terminal();
        let style = OutputStyle::detect(&stderr);
        let invalidated = Arc::default();
        Self::Job(
            ShellOutput::new(
                JobOutput::new(stderr, "ANSI_CAPTURE_STDERR", Arc::clone(&invalidated)),
                JobOutput::new(stdout, "ANSI_CAPTURE_STDOUT", Arc::clone(&invalidated)),
                turn,
                style,
                stdout_terminal,
                stderr_terminal,
            )
            .with_terminal(&io::stderr(), invalidated),
        )
    }

    pub(super) fn is_human(&self) -> bool {
        match self {
            Self::Human(_renderer) => true,
            Self::Shell(_output) => false,
            Self::Job(_output) => false,
            Self::Pipe(_output) => false,
            Self::Json => false,
        }
    }

    pub(super) fn begin_submission(&mut self, turn: u64, mode: PresentationMode) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.begin_submission(turn, mode),
            Self::Shell(output) => output.begin_submission(turn),
            Self::Job(output) => output.begin_submission(turn),
            Self::Pipe(output) => output.set_turn(turn),
            Self::Json => Ok(()),
        }
    }

    pub(super) fn render(&mut self, output: &InterpreterEvent) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.render(output),
            Self::Shell(presenter) => {
                require_open_output(&io::stdout())?;
                require_open_output(&io::stderr())?;
                presenter.render(output)
            }
            Self::Job(presenter) => presenter.render(output),
            Self::Pipe(presenter) => presenter.render(output),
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
            Self::Shell(output) => output.flush(),
            Self::Job(output) => output.flush(),
            Self::Pipe(output) => output.finish(),
            Self::Json => io::stdout().flush(),
        }
    }

    pub(super) fn finish_turn(&mut self, completion: TurnOutcome) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.finish_turn(completion),
            Self::Shell(output) => output.finish_turn(completion),
            Self::Job(output) => output.finish_turn(completion),
            Self::Pipe(output) => output.finish_turn(),
            Self::Json => io::stdout().flush(),
        }
    }
}

/// Keeps runtime completion distinct from whether a host accepted the request.
pub(super) struct SubmissionOutcome {
    pub(super) action: Result<InterpreterOutcome, InterpreterError>,
    pub(super) completion: TurnOutcome,
}

/// Submits one request and renders everything it produces.
///
/// The interpreter returns a failed turn's error rather than emitting it, so
/// the closing `TurnFinished` event is held back until that error has been
/// rendered; a consumer of the stream then sees the failure before the
/// outcome that classifies it.
pub(super) fn submit_interpreter_request(
    backend: &mut dyn SessionHost,
    request: InterpreterRequest,
    turn: Option<u64>,
    fallback_turn: u64,
    output: &mut CliOutput,
) -> Result<SubmissionOutcome, CliError> {
    let mode = presentation_mode(&request);
    output.begin_submission(turn.unwrap_or(fallback_turn), mode)?;
    let cancellation = backend.cancellation_flag();
    let mut render_error = None;
    let mut finished = None;
    let mut emit = |event| {
        if render_error.is_some() {
            return;
        }
        if let InterpreterEvent::TurnFinished {
            turn: _turn,
            outcome,
            steps: _steps,
            elapsed_millis: _elapsed_millis,
        } = &event
        {
            let completion = *outcome;
            finished = Some((event, completion));
            return;
        }
        if let Err(error) = output.render(&event) {
            cancellation.store(true, Ordering::SeqCst);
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
    let completion = match finished {
        Some((finished, completion)) => {
            output.render(&finished)?;
            completion
        }
        None => turn_outcome(&action),
    };
    output.finish_turn(completion)?;
    Ok(SubmissionOutcome { action, completion })
}

fn presentation_mode(request: &InterpreterRequest) -> PresentationMode {
    match request {
        InterpreterRequest::Text(_text) => PresentationMode::CompactAgentTurn,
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
        InterpreterRequest,
    };

    struct CompletedHost {
        completion: TurnOutcome,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::interpreter::SessionHost for CompletedHost {
        fn submit(
            &mut self,
            _request: InterpreterRequest,
            emit: &mut dyn FnMut(InterpreterEvent),
        ) -> Result<InterpreterOutcome, InterpreterError> {
            emit(InterpreterEvent::TurnFinished {
                turn: 1,
                outcome: self.completion,
                steps: 1,
                elapsed_millis: 1,
            });
            Ok(InterpreterOutcome::Continue)
        }
        fn cancel(&mut self) {
            self.cancelled
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        fn cancellation_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
            std::sync::Arc::clone(&self.cancelled)
        }
        fn skill_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn next_turn(&self) -> u64 {
            2
        }
        fn session_name(&self) -> &str {
            "test-session"
        }
        fn session_display_name(&self) -> &str {
            "test-session"
        }
    }

    #[test]
    fn reported_turn_outcome_overrides_successful_host_submission() {
        for completion in [
            TurnOutcome::Failed,
            TurnOutcome::Blocked,
            TurnOutcome::Cancelled,
        ] {
            let mut host = CompletedHost {
                completion,
                cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            };
            let mut output = super::CliOutput::Pipe(crate::ui::terminal::PipeOutput::new(
                1,
                crate::ui::OutputStyle::Plain,
            ));
            let result = super::submit_interpreter_request(
                &mut host,
                InterpreterRequest::Text(String::from("request")),
                Some(1),
                1,
                &mut output,
            )
            .unwrap();
            assert!(result.action.is_ok());
            assert_eq!(result.completion, completion);
        }
    }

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
            presentation_mode(&InterpreterRequest::Command(InterpreterCommand::Skills)),
            PresentationMode::Detailed
        );
    }

    #[test]
    fn completion_distinguishes_success_from_failure() {
        assert_eq!(
            turn_outcome(&Ok(InterpreterOutcome::Continue)),
            TurnOutcome::Succeeded
        );
        assert_eq!(
            turn_outcome(&Err(InterpreterError::StepLimit { limit: 1 })),
            TurnOutcome::Failed
        );
    }
}
