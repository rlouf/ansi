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
    AnswerPlacement, BackgroundSafeWriter, PipeOutput, ShellOutput, require_open_output,
};
use crate::ui::{DetailHint, HumanTurnPresenter, OutputStyle, PresentationMode};

use super::CliError;

/// How a run's events are written for the caller: `OutputFormat` is for a
/// command's one result, this is for a turn's stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventEncoding {
    /// Rendered for a person or narrated for a pipe.
    Rendered,
    /// Versioned newline-delimited JSON.
    JsonLines,
}

impl EventEncoding {
    pub const fn from_jsonl_flag(jsonl: bool) -> Self {
        if jsonl {
            Self::JsonLines
        } else {
            Self::Rendered
        }
    }
}

pub enum CliOutput {
    Human(HumanTurnPresenter<io::Stdout>),
    OneShot(ShellOutput<io::Stderr, io::Stdout>),
    Shell(ShellOutput<BackgroundSafeWriter<io::Stderr>, BackgroundSafeWriter<io::Stdout>>),
    Pipe(PipeOutput),
    Json,
}

impl CliOutput {
    pub fn new(turn: u64, format: EventEncoding, hint: DetailHint) -> Self {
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

    pub fn shell(turn: u64, format: EventEncoding) -> Self {
        match format {
            EventEncoding::JsonLines => return Self::Json,
            EventEncoding::Rendered => {}
        }
        let stdout = io::stdout();
        let stderr = io::stderr();
        let answer = AnswerPlacement::for_streams(stdout.is_terminal(), stderr.is_terminal());
        let style = OutputStyle::detect(&stderr);
        let invalidated = Arc::default();
        Self::Shell(
            ShellOutput::new(
                BackgroundSafeWriter::new(stderr, Arc::clone(&invalidated)),
                BackgroundSafeWriter::new(stdout, Arc::clone(&invalidated)),
                turn,
                style,
                answer,
            )
            .with_terminal(&io::stderr(), invalidated),
        )
    }

    pub fn one_shot(turn: u64, format: EventEncoding) -> Self {
        let stdout = io::stdout();
        let stderr = io::stderr();
        Self::one_shot_for_streams(
            turn,
            format,
            stdout.is_terminal(),
            stderr.is_terminal(),
            OutputStyle::detect(&stderr),
        )
    }

    fn one_shot_for_streams(
        turn: u64,
        format: EventEncoding,
        stdout_terminal: bool,
        stderr_terminal: bool,
        stderr_style: OutputStyle,
    ) -> Self {
        match format {
            EventEncoding::JsonLines => return Self::Json,
            EventEncoding::Rendered => {}
        }
        if !stdout_terminal && !stderr_terminal {
            return Self::Pipe(PipeOutput::new(turn, OutputStyle::Plain));
        }
        let answer = AnswerPlacement::for_streams(stdout_terminal, stderr_terminal);
        Self::OneShot(
            ShellOutput::new(io::stderr(), io::stdout(), turn, stderr_style, answer)
                .with_terminal(&io::stderr(), Arc::default()),
        )
    }

    pub fn begin_submission(&mut self, turn: u64, mode: PresentationMode) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.begin_submission(turn, mode),
            Self::Shell(output) => output.begin_submission(turn),
            Self::OneShot(output) => output.begin_submission(turn),
            Self::Pipe(output) => output.set_turn(turn),
            Self::Json => Ok(()),
        }
    }

    pub fn render(&mut self, output: &InterpreterEvent) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.render(output),
            Self::Shell(presenter) => {
                require_open_output(&io::stdout())?;
                require_open_output(&io::stderr())?;
                presenter.render(output)
            }
            Self::OneShot(presenter) => {
                require_open_output(&io::stdout())?;
                require_open_output(&io::stderr())?;
                presenter.render(output)
            }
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

    pub fn finish(&mut self) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.flush(),
            Self::Shell(output) => output.flush(),
            Self::OneShot(output) => output.flush(),
            Self::Pipe(output) => output.finish(),
            Self::Json => io::stdout().flush(),
        }
    }

    pub fn finish_turn(&mut self, completion: TurnOutcome) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.finish_turn(completion),
            Self::Shell(output) => output.finish_turn(completion),
            Self::OneShot(output) => output.finish_one_shot(completion),
            Self::Pipe(output) => output.finish_turn(completion),
            Self::Json => io::stdout().flush(),
        }
    }
}

/// Keeps runtime completion distinct from whether a host accepted the request.
pub struct SubmissionOutcome {
    pub action: Result<InterpreterOutcome, InterpreterError>,
    pub completion: TurnOutcome,
}

/// Submits one request and renders everything it produces.
///
/// The interpreter returns a failed turn's error rather than emitting it, so
/// the closing `TurnFinished` event is held back until that error has been
/// rendered; a consumer of the stream then sees the failure before the
/// outcome that classifies it.
pub fn submit_interpreter_request(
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
            let result = input.poll().and_then(|keys| {
                if let CliOutput::Human(presenter) = output {
                    if keys.expand_command {
                        presenter.expand_command()?;
                    }
                    if keys.toggle_peek {
                        presenter.toggle_peek()?;
                    }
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
        InterpreterRequest::Text(_)
        | InterpreterRequest::Command(crate::interpreter::InterpreterCommand::Compact(_)) => {
            PresentationMode::CompactAgentTurn
        }
        InterpreterRequest::Command(_) => PresentationMode::Detailed,
    }
}

fn turn_outcome(action: &Result<InterpreterOutcome, InterpreterError>) -> TurnOutcome {
    match action {
        Ok(_outcome) => TurnOutcome::Succeeded,
        Err(error) => error.turn_outcome(),
    }
}

#[cfg(test)]
mod tests;
