//! Routes interpreter events to a person, a pipe, or a JSON-lines consumer.
//!
//! A pipe receives only the final assistant answer on stdout; everything the
//! agent did on the way is narrated on stderr through the plain renderer so
//! scripts can capture the answer without losing the trace.

use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::json;

use crate::interpreter::{
    InterpreterError, InterpreterEvent, InterpreterOutcome, InterpreterRequest,
    RUNTIME_EVENT_SCHEMA, SessionHost, TurnOutcome, runtime_event_value,
};
use crate::ui::terminal::{
    AnswerPlacement, ChildOutput, PipeOutput, ShellOutput, require_open_output,
};
use crate::ui::{DetailHint, HumanTurnPresenter, OutputStyle, PresentationMode};

use super::CliError;

/// How a run's events are written for the caller: `OutputFormat` is for a
/// command's one result, this is for a turn's stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum EventEncoding {
    /// Rendered for a person or narrated for a pipe.
    Rendered,
    /// Versioned newline-delimited JSON.
    JsonLines,
}

impl EventEncoding {
    pub(super) const fn from_jsonl_flag(jsonl: bool) -> Self {
        if jsonl {
            Self::JsonLines
        } else {
            Self::Rendered
        }
    }
}

pub(super) enum CliOutput {
    Human(HumanTurnPresenter<io::Stdout>),
    OneShot(ShellOutput<io::Stderr, io::Stdout>),
    Shell(ShellOutput<io::Stderr, io::Stdout>),
    Child(ShellOutput<ChildOutput<io::Stderr>, ChildOutput<io::Stdout>>),
    Pipe(PipeOutput),
    Json,
}

impl CliOutput {
    pub(super) fn new(turn: u64, format: EventEncoding, hint: DetailHint) -> Self {
        match format {
            EventEncoding::JsonLines => return Self::Json,
            EventEncoding::Rendered => {}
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

    pub(super) fn shell(turn: u64, format: EventEncoding) -> Self {
        match format {
            EventEncoding::JsonLines => return Self::Json,
            EventEncoding::Rendered => {}
        }
        let stdout = io::stdout();
        let stderr = io::stderr();
        let answer = AnswerPlacement::for_streams(stdout.is_terminal(), stderr.is_terminal());
        let style = OutputStyle::detect(&stderr);
        Self::Shell(
            ShellOutput::new(stderr, stdout, turn, style, answer)
                .with_terminal(&io::stderr(), Arc::default()),
        )
    }

    pub(super) fn child(turn: u64, format: EventEncoding) -> Self {
        match format {
            EventEncoding::JsonLines => return Self::Json,
            EventEncoding::Rendered => {}
        }
        let stdout = io::stdout();
        let stderr = io::stderr();
        let answer = AnswerPlacement::for_streams(stdout.is_terminal(), stderr.is_terminal());
        let style = OutputStyle::detect(&stderr);
        let invalidated = Arc::default();
        Self::Child(
            ShellOutput::new(
                ChildOutput::new(stderr, "ANSI_CAPTURE_STDERR", Arc::clone(&invalidated)),
                ChildOutput::new(stdout, "ANSI_CAPTURE_STDOUT", Arc::clone(&invalidated)),
                turn,
                style,
                answer,
            )
            .with_terminal(&io::stderr(), invalidated),
        )
    }

    pub(super) fn one_shot(turn: u64, format: EventEncoding) -> Self {
        match format {
            EventEncoding::JsonLines => return Self::Json,
            EventEncoding::Rendered => {}
        }
        if !io::stdout().is_terminal() {
            return Self::Pipe(PipeOutput::new(turn, OutputStyle::Plain));
        }
        Self::OneShot(
            ShellOutput::new(
                io::stderr(),
                io::stdout(),
                turn,
                OutputStyle::detect(&io::stderr()),
                AnswerPlacement::Stream,
            )
            .with_terminal(&io::stderr(), Arc::default()),
        )
    }

    pub(super) fn begin_submission(&mut self, turn: u64, mode: PresentationMode) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.begin_submission(turn, mode),
            Self::Shell(output) | Self::OneShot(output) => output.begin_submission(turn),
            Self::Child(output) => output.begin_submission(turn),
            Self::Pipe(output) => output.set_turn(turn),
            Self::Json => Ok(()),
        }
    }

    pub(super) fn render(&mut self, output: &InterpreterEvent) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.render(output),
            Self::Shell(presenter) | Self::OneShot(presenter) => {
                require_open_output(&io::stdout())?;
                require_open_output(&io::stderr())?;
                presenter.render(output)
            }
            Self::Child(presenter) => presenter.render(output),
            Self::Pipe(presenter) => presenter.render(output),
            Self::Json => {
                let output = serde_json::to_string(&json!({
                    "schema": RUNTIME_EVENT_SCHEMA,
                    "event": runtime_event_value(output),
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
            Self::Shell(output) | Self::OneShot(output) => output.flush(),
            Self::Child(output) => output.flush(),
            Self::Pipe(output) => output.finish(),
            Self::Json => io::stdout().flush(),
        }
    }

    pub(super) fn finish_turn(&mut self, completion: TurnOutcome) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.finish_turn(completion),
            Self::Shell(output) => output.finish_turn(completion),
            Self::OneShot(output) => output.finish_one_shot(completion),
            Self::Child(output) => output.finish_turn(completion),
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
    mut input: Option<&mut crate::ui::line::ExecutionInput<'_>>,
) -> Result<SubmissionOutcome, CliError> {
    let mode = presentation_mode(&request);
    output.begin_submission(turn.unwrap_or(fallback_turn), mode)?;
    let disconnected = backend.disconnection_flag();
    let mut render_error = None;
    let mut finished = None;
    let mut emit = |event| {
        if render_error.is_some() {
            return;
        }
        if let Some(input) = input.as_mut() {
            let result = input.poll().and_then(|expand| {
                if expand && let CliOutput::Human(presenter) = output {
                    presenter.expand_command()?;
                }
                Ok(())
            });
            if let Err(error) = result {
                disconnected.store(true, Ordering::SeqCst);
                render_error = Some(error);
                return;
            }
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
            disconnected.store(true, Ordering::SeqCst);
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

#[cfg(test)]
mod tests {
    use super::{PresentationMode, TurnOutcome, presentation_mode, turn_outcome};
    use crate::interpreter::{
        InterpreterCommand, InterpreterError, InterpreterEvent, InterpreterOutcome,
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
                None,
            )
            .unwrap();
            assert!(result.action.is_ok());
            assert_eq!(result.completion, completion);
        }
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
