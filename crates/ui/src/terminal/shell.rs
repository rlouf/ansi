//! Presenters for a turn run from a shell: the narration goes to stderr while
//! the answer goes wherever a pipeline can compose it.

use std::io::{self, IsTerminal, Write};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{DetailHint, HumanTurnPresenter, OutputStyle, PresentationMode, ReplRenderer};
use ansi_interpreter::{InterpreterEvent, TurnOutcome};

use super::background_process;

const MAX_ASSISTANT_BYTES: usize = 1024 * 1024;

/// Wraps a stream so writes aimed at the controlling terminal are silently
/// dropped while the process runs in the background (avoiding `SIGTTOU` stops
/// or interleaving narration over the user's shell prompt), while redirected
/// files and pipes receive output normally.
pub struct BackgroundSafeWriter<W> {
    stream: W,
    invalidated: Arc<AtomicBool>,
}

impl<W> BackgroundSafeWriter<W> {
    /// Wraps `stream`, marking `invalidated` whenever background terminal
    /// writes are suppressed so foreground resumption redraws cleanly.
    #[must_use]
    pub fn new(stream: W, invalidated: Arc<AtomicBool>) -> Self {
        Self {
            stream,
            invalidated,
        }
    }
}

impl<W: Write + IsTerminal> Write for BackgroundSafeWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if background_process() && self.stream.is_terminal() {
            self.invalidated.store(true, Ordering::SeqCst);
            return Ok(bytes.len());
        }
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if background_process() && self.stream.is_terminal() {
            return Ok(());
        }
        self.stream.flush()
    }
}

/// Where a shell turn's final answer goes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnswerPlacement {
    /// Indented under the narration on stderr, for a person watching both streams.
    Inline,
    /// Verbatim on stdout, for a pipeline to consume.
    Stream,
}

impl AnswerPlacement {
    /// Shows the answer inline only when both standard streams reach a terminal.
    pub const fn for_streams(stdout_terminal: bool, stderr_terminal: bool) -> Self {
        if stdout_terminal && stderr_terminal {
            Self::Inline
        } else {
            Self::Stream
        }
    }
}

/// Keeps generated artifacts composable while the shell displays agent activity.
pub struct ShellOutput<T, W> {
    trace: HumanTurnPresenter<T>,
    writer: W,
    assistant: String,
    answer: AnswerPlacement,
}

impl<T: Write, W: Write> ShellOutput<T, W> {
    /// Narrates on `trace` and delivers the answer where `answer` says.
    pub fn new(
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
    pub fn with_terminal(mut self, stream: &impl AsFd, invalidated: Arc<AtomicBool>) -> Self {
        self.trace = self.trace.with_terminal(stream, invalidated);
        self
    }

    /// Reports where this presenter places the final answer.
    #[must_use]
    pub const fn answer_placement(&self) -> AnswerPlacement {
        self.answer
    }

    /// Starts one turn's narration.
    pub fn begin_submission(&mut self, turn: u64) -> io::Result<()> {
        self.assistant.clear();
        self.trace
            .begin_submission(turn, PresentationMode::CompactAgentTurn)
    }

    /// Routes one event to the narration or the pending answer.
    pub fn render(&mut self, event: &InterpreterEvent) -> io::Result<()> {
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
    pub fn finish_turn(&mut self, completion: TurnOutcome) -> io::Result<()> {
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
    pub fn finish_one_shot(&mut self, completion: TurnOutcome) -> io::Result<()> {
        let had_activity = self.trace.retain_completed_activity()?;
        self.trace.flush()?;
        let has_answer = completion == TurnOutcome::Succeeded && !self.assistant.is_empty();
        let answer_ends_with_blank = self.assistant.ends_with("\n\n");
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
        if self.answer == AnswerPlacement::Inline && has_answer && !answer_ends_with_blank {
            self.trace.blank_line()?;
        }
        Ok(())
    }

    /// Flushes both streams.
    pub fn flush(&mut self) -> io::Result<()> {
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
        | InterpreterEvent::TurnUsage(_)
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
pub struct PipeOutput {
    trace: ReplRenderer<io::Stderr>,
    assistant: String,
}

impl PipeOutput {
    /// Narrates turn `turn` on stderr in `style`.
    pub fn new(turn: u64, style: OutputStyle) -> Self {
        Self {
            trace: ReplRenderer::new(io::stderr(), turn, style),
            assistant: String::new(),
        }
    }

    /// Moves the narration to `turn`.
    pub fn set_turn(&mut self, turn: u64) -> io::Result<()> {
        self.trace.set_turn(turn)
    }

    /// Routes one event to the narration or the pending answer.
    pub fn render(&mut self, output: &InterpreterEvent) -> io::Result<()> {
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

    /// Closes the narration for the turn; discards any unfinished answer when
    /// the turn did not succeed, and leaves a succeeded answer for [`Self::finish`].
    pub fn finish_turn(&mut self, completion: TurnOutcome) -> io::Result<()> {
        if completion != TurnOutcome::Succeeded {
            self.assistant.clear();
        }
        self.trace.flush()
    }

    /// Writes the retained answer to stdout, newline-terminated.
    pub fn finish(&mut self) -> io::Result<()> {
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
