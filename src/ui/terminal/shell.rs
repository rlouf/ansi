//! Presenters for a turn run from a shell: the narration goes to stderr while
//! the answer goes wherever a pipeline can compose it.

use std::io::{self, IsTerminal, Write};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::sys::stat::fstat;

use crate::interpreter::{InterpreterEvent, TurnOutcome};
use crate::ui::{DetailHint, HumanTurnPresenter, OutputStyle, PresentationMode, ReplRenderer};

use super::background_process;

const MAX_ASSISTANT_BYTES: usize = 1024 * 1024;

/// A child's stream as the runtime captures it.
///
/// While the child runs in the background, writes that would land on the
/// terminal are dropped and the terminal is marked invalidated, and writes
/// that would only duplicate the runtime's own capture file are dropped
/// silently. Everything else reaches the stream unchanged.
pub(crate) struct ChildOutput<W> {
    stream: W,
    capture_variable: &'static str,
    invalidated: Arc<AtomicBool>,
}

impl<W> ChildOutput<W> {
    /// Wraps `stream`; `capture_variable` names the environment variable the
    /// runtime sets to the path of its capture file for this stream.
    pub(crate) fn new(
        stream: W,
        capture_variable: &'static str,
        invalidated: Arc<AtomicBool>,
    ) -> Self {
        Self {
            stream,
            capture_variable,
            invalidated,
        }
    }
}

impl<W: Write + IsTerminal + AsFd> Write for ChildOutput<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if background_process() {
            if self.stream.is_terminal() {
                self.invalidated.store(true, Ordering::SeqCst);
                return Ok(bytes.len());
            }
            if let Ok(path) = std::env::var(self.capture_variable)
                && let Ok(capture) = std::fs::File::open(path)
                && let (Ok(capture), Ok(output)) = (fstat(&capture), fstat(&self.stream))
                && capture.st_dev == output.st_dev
                && capture.st_ino == output.st_ino
            {
                return Ok(bytes.len());
            }
        }
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Where a shell turn's final answer goes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AnswerPlacement {
    /// Indented under the narration on stderr, for a person watching both streams.
    Inline,
    /// Verbatim on stdout, for a pipeline to consume.
    Stream,
}

impl AnswerPlacement {
    /// Shows the answer inline only when both standard streams reach a terminal.
    pub(crate) const fn for_streams(stdout_terminal: bool, stderr_terminal: bool) -> Self {
        if stdout_terminal && stderr_terminal {
            Self::Inline
        } else {
            Self::Stream
        }
    }
}

/// Keeps generated artifacts composable while the shell displays agent activity.
pub(crate) struct ShellOutput<T, W> {
    trace: HumanTurnPresenter<T>,
    writer: W,
    assistant: String,
    answer: AnswerPlacement,
}

impl<T: Write, W: Write> ShellOutput<T, W> {
    /// Narrates on `trace` and delivers the answer where `answer` says.
    pub(crate) fn new(
        trace: T,
        writer: W,
        turn: u64,
        style: OutputStyle,
        answer: AnswerPlacement,
    ) -> Self {
        Self {
            trace: HumanTurnPresenter::new(trace, turn, style)
                .with_detail_hint(DetailHint::Omitted)
                .with_durable_plain_activity(),
            writer,
            assistant: String::new(),
            answer,
        }
    }

    /// Follows the terminal behind `stream` for geometry and cursor ownership.
    pub(crate) fn with_terminal(
        mut self,
        stream: &impl AsFd,
        invalidated: Arc<AtomicBool>,
    ) -> Self {
        self.trace = self.trace.with_terminal(stream, invalidated);
        self
    }

    /// Starts one turn's narration.
    pub(crate) fn begin_submission(&mut self, turn: u64) -> io::Result<()> {
        self.assistant.clear();
        self.trace
            .begin_submission(turn, PresentationMode::CompactAgentTurn)
    }

    /// Routes one event to the narration or the pending answer.
    pub(crate) fn render(&mut self, event: &InterpreterEvent) -> io::Result<()> {
        if let InterpreterEvent::TurnStarted {
            turn,
            input: _input,
        } = event
        {
            return self.begin_submission(*turn);
        }
        match route(event) {
            Route::ReplaceAnswer(text) => {
                self.assistant.clear();
                self.append(text)
            }
            Route::ExtendAnswer(text) => self.append(text),
            Route::ActionResetsAnswer => {
                self.assistant.clear();
                self.trace.render(event)
            }
            Route::Narrate => self.trace.render(event),
        }
    }

    fn append(&mut self, text: &str) -> io::Result<()> {
        if self.assistant.len().saturating_add(text.len()) > MAX_ASSISTANT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "assistant output exceeds the 1 MiB limit",
            ));
        }
        self.assistant.push_str(text);
        Ok(())
    }

    /// Delivers the answer and closes the narration for the turn.
    pub(crate) fn finish_turn(&mut self, completion: TurnOutcome) -> io::Result<()> {
        let _had_activity = self.trace.retain_completed_activity()?;
        let needs_separator = match (completion, self.answer) {
            (TurnOutcome::Succeeded, AnswerPlacement::Stream) => {
                !self.assistant.is_empty() && !self.assistant.ends_with('\n')
            }
            (TurnOutcome::Succeeded, AnswerPlacement::Inline)
            | (
                TurnOutcome::Failed | TurnOutcome::Blocked | TurnOutcome::Cancelled,
                AnswerPlacement::Inline | AnswerPlacement::Stream,
            ) => false,
        };
        match (completion, self.answer) {
            (TurnOutcome::Succeeded, AnswerPlacement::Inline) => {
                if !self.assistant.is_empty() {
                    self.trace.render_shell_answer(&self.assistant)?;
                }
            }
            (TurnOutcome::Succeeded, AnswerPlacement::Stream) => {
                self.writer.write_all(self.assistant.as_bytes())?;
            }
            (
                TurnOutcome::Failed | TurnOutcome::Blocked | TurnOutcome::Cancelled,
                AnswerPlacement::Inline | AnswerPlacement::Stream,
            ) => {}
        }
        self.assistant.clear();
        self.writer.flush()?;
        if needs_separator {
            self.trace.blank_line()?;
        }
        self.trace.finish_turn(completion)?;
        self.trace.blank_line()
    }

    /// Prints a plain one-shot answer while retaining tool activity without a turn summary.
    pub(crate) fn finish_one_shot(&mut self, completion: TurnOutcome) -> io::Result<()> {
        let had_activity = self.trace.retain_completed_activity()?;
        self.trace.flush()?;
        let has_answer = completion == TurnOutcome::Succeeded && !self.assistant.is_empty();
        if self.answer == AnswerPlacement::Inline && had_activity && has_answer {
            self.trace.blank_line()?;
        }
        if completion == TurnOutcome::Succeeded {
            self.writer.write_all(self.assistant.as_bytes())?;
            if !self.assistant.is_empty() && !self.assistant.ends_with('\n') {
                self.writer.write_all(b"\n")?;
            }
        }
        self.assistant.clear();
        self.writer.flush()?;
        if self.answer == AnswerPlacement::Inline && has_answer {
            self.trace.blank_line()?;
        }
        Ok(())
    }

    /// Flushes both streams.
    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.trace.flush()?;
        self.writer.flush()
    }

    #[cfg(test)]
    fn into_inner(self) -> io::Result<(T, W)> {
        Ok((self.trace.into_inner()?, self.writer))
    }
}

/// What a shell presenter does with one event.
enum Route<'a> {
    /// A complete assistant message replaces the pending answer.
    ReplaceAnswer(&'a str),
    /// A streamed fragment extends the pending answer.
    ExtendAnswer(&'a str),
    /// A tool action: what the model said before it was commentary, so the
    /// pending answer resets and the action is narrated.
    ActionResetsAnswer,
    /// Narrated without touching the pending answer.
    Narrate,
}

fn route(event: &InterpreterEvent) -> Route<'_> {
    match event {
        InterpreterEvent::AssistantText(text) => Route::ReplaceAnswer(text),
        InterpreterEvent::AssistantDelta(text) => Route::ExtendAnswer(text),
        InterpreterEvent::ShellCommand(_)
        | InterpreterEvent::FileEdited(_)
        | InterpreterEvent::ActionStarted(_)
        | InterpreterEvent::Status(_)
        | InterpreterEvent::Inspection(_) => Route::ActionResetsAnswer,
        InterpreterEvent::TurnStarted { turn: _, input: _ }
        | InterpreterEvent::ActionFinished(_)
        | InterpreterEvent::ReasoningDelta(_)
        | InterpreterEvent::TurnFinished {
            turn: _,
            outcome: _,
            steps: _,
            elapsed_millis: _,
        }
        | InterpreterEvent::CommandResult(_)
        | InterpreterEvent::Activity(_)
        | InterpreterEvent::Subagents(_)
        | InterpreterEvent::ActivityFinished(_)
        | InterpreterEvent::Notice(_)
        | InterpreterEvent::Error(_) => Route::Narrate,
    }
}

/// Narrates on stderr and keeps only the assistant text that follows the
/// last tool activity for stdout.
///
/// Text the model emits before calling a tool is commentary on its way to the
/// answer, so any tool event discards what was accumulated so far.
pub(crate) struct PipeOutput {
    trace: ReplRenderer<io::Stderr>,
    assistant: String,
}

impl PipeOutput {
    /// Narrates turn `turn` on stderr in `style`.
    pub(crate) fn new(turn: u64, style: OutputStyle) -> Self {
        Self {
            trace: ReplRenderer::new(io::stderr(), turn, style),
            assistant: String::new(),
        }
    }

    /// Moves the narration to `turn`.
    pub(crate) fn set_turn(&mut self, turn: u64) -> io::Result<()> {
        self.trace.set_turn(turn)
    }

    /// Routes one event to the narration or the pending answer.
    pub(crate) fn render(&mut self, output: &InterpreterEvent) -> io::Result<()> {
        match route(output) {
            Route::ReplaceAnswer(text) => {
                self.assistant.clear();
                self.assistant.push_str(text);
                Ok(())
            }
            Route::ExtendAnswer(text) => {
                self.assistant.push_str(text);
                Ok(())
            }
            Route::ActionResetsAnswer => {
                self.assistant.clear();
                self.trace.render(output)
            }
            Route::Narrate => self.trace.render(output),
        }
    }

    /// Closes the narration for the turn; the answer waits for [`Self::finish`].
    pub(crate) fn finish_turn(&mut self) -> io::Result<()> {
        self.trace.flush()
    }

    /// Writes the retained answer to stdout, newline-terminated.
    pub(crate) fn finish(&mut self) -> io::Result<()> {
        self.trace.flush()?;
        let mut stdout = io::stdout().lock();
        stdout.write_all(self.assistant.as_bytes())?;
        if !self.assistant.is_empty() && !self.assistant.ends_with('\n') {
            stdout.write_all(b"\n")?;
        }
        self.assistant.clear();
        stdout.flush()
    }
}

#[cfg(test)]
mod tests;
