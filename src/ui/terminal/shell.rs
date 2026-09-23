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
        self.trace.retain_completed_activity()?;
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
        self.trace.retain_completed_activity()?;
        self.trace.flush()?;
        if completion == TurnOutcome::Succeeded {
            self.writer.write_all(self.assistant.as_bytes())?;
            if !self.assistant.is_empty() && !self.assistant.ends_with('\n') {
                self.writer.write_all(b"\n")?;
            }
        }
        self.assistant.clear();
        self.writer.flush()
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
mod tests {
    use super::{AnswerPlacement, MAX_ASSISTANT_BYTES, ShellOutput, TurnOutcome};
    use crate::interpreter::InterpreterEvent;

    #[test]
    fn one_shot_keeps_tool_rows_and_prints_a_plain_answer_without_a_summary() {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Ansi,
            AnswerPlacement::Stream,
        );
        output.begin_submission(1).unwrap();
        for event in completed_command("cargo test", crate::interpreter::CommandOutcome::Succeeded)
        {
            output.render(&event).unwrap();
        }
        output
            .render(&InterpreterEvent::AssistantText("All tests pass.".into()))
            .unwrap();
        output.finish_one_shot(TurnOutcome::Succeeded).unwrap();
        let (trace, answer) = output.into_inner().unwrap();
        assert_eq!(answer, b"All tests pass.\n");
        let trace = screen(&trace);
        assert!(trace.contains("✓ ran · $ cargo test"), "{trace}");
        assert!(!trace.contains("command passed"), "{trace}");
        assert!(!trace.contains("for details"), "{trace}");
    }

    #[test]
    fn one_shot_discards_an_unfinished_answer_on_failure() {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Plain,
            AnswerPlacement::Stream,
        );
        output.begin_submission(1).unwrap();
        output
            .render(&InterpreterEvent::AssistantDelta("unfinished".into()))
            .unwrap();
        output
            .render(&InterpreterEvent::Error("model failed".into()))
            .unwrap();
        output.finish_one_shot(TurnOutcome::Failed).unwrap();
        let (trace, answer) = output.into_inner().unwrap();
        assert!(answer.is_empty());
        assert!(String::from_utf8(trace).unwrap().contains("model failed"));
    }

    fn screen(bytes: &[u8]) -> String {
        let mut terminal = vt100::Parser::new(80, 120, 0);
        for byte in bytes {
            if *byte == b'\n' {
                terminal.process(b"\r");
            }
            terminal.process(&[*byte]);
        }
        terminal.screen().contents()
    }

    fn completed_command(
        command: &str,
        outcome: crate::interpreter::CommandOutcome,
    ) -> [InterpreterEvent; 2] {
        [
            InterpreterEvent::ShellCommand(command.to_owned()),
            InterpreterEvent::CommandResult(crate::interpreter::CommandResult {
                outcome,
                exit_code: Some(
                    if outcome == crate::interpreter::CommandOutcome::Succeeded {
                        0
                    } else {
                        1
                    },
                ),
                duration_millis: 140,
                captured_lines: 30,
                capture_truncated: false,
                excerpt: vec![String::from("private captured evidence")],
            }),
        ]
    }

    #[test]
    fn final_shell_screen_retains_only_the_visible_completed_tail_above_the_answer() {
        use crate::interpreter::{ActivityKind, CommandOutcome, InterpreterActivity};
        for terminal_answer in [true, false] {
            let mut output = ShellOutput::new(
                b"earlier shell output\n$ ansi task".to_vec(),
                Vec::new(),
                1,
                crate::ui::OutputStyle::Ansi,
                AnswerPlacement::for_streams(terminal_answer, true),
            );
            output.begin_submission(1).unwrap();
            for command in 1..=7 {
                let outcome = if command == 6 {
                    CommandOutcome::Failed
                } else {
                    CommandOutcome::Succeeded
                };
                for event in completed_command(&format!("command-{command}"), outcome) {
                    output.render(&event).unwrap();
                }
            }
            output
                .render(&InterpreterEvent::Activity(InterpreterActivity {
                    kind: ActivityKind::Thinking { attempt: 1 },
                    elapsed_millis: 1_000,
                }))
                .unwrap();
            output
                .render(&InterpreterEvent::AssistantText(String::from(
                    "Final answer",
                )))
                .unwrap();
            output.finish_turn(TurnOutcome::Succeeded).unwrap();
            output.finish_turn(TurnOutcome::Succeeded).unwrap();
            output.flush().unwrap();
            output.begin_submission(2).unwrap();
            output
                .render(&InterpreterEvent::AssistantText(String::from(
                    "Next answer",
                )))
                .unwrap();
            output.finish_turn(TurnOutcome::Succeeded).unwrap();
            let (trace, artifact) = output.into_inner().unwrap();
            let trace = screen(&trace);
            assert!(
                trace.starts_with("earlier shell output\n$ ansi task"),
                "{trace}"
            );
            assert_eq!(trace.matches("… 4 earlier actions").count(), 1, "{trace}");
            assert!(!trace.contains("command-4"), "{trace}");
            for row in [
                "✓ ran · $ command-5",
                "✗ failed · $ command-6",
                "✓ ran · $ command-7",
            ] {
                assert_eq!(trace.matches(row).count(), 1, "{trace}");
            }
            assert!(!trace.contains("thinking"), "{trace}");
            assert!(!trace.contains("running"), "{trace}");
            assert!(!trace.contains("private captured evidence"), "{trace}");
            if terminal_answer {
                assert!(artifact.is_empty());
                assert!(
                    trace.find("command-7").unwrap() < trace.find("    Final answer").unwrap(),
                    "{trace}"
                );
                assert_eq!(trace.matches("Final answer").count(), 1, "{trace}");
                assert_eq!(trace.matches("Next answer").count(), 1, "{trace}");
            } else {
                assert_eq!(artifact, b"Final answerNext answer");
                assert!(!trace.contains("Final answer"), "{trace}");
            }
        }
    }

    #[test]
    fn empty_and_interrupted_shell_answers_retain_completed_work_without_completing_active_work() {
        use crate::interpreter::CommandOutcome;
        for completion in [
            TurnOutcome::Succeeded,
            TurnOutcome::Failed,
            TurnOutcome::Blocked,
            TurnOutcome::Cancelled,
        ] {
            let mut output = ShellOutput::new(
                Vec::new(),
                Vec::new(),
                1,
                crate::ui::OutputStyle::Ansi,
                AnswerPlacement::Inline,
            );
            output.begin_submission(1).unwrap();
            for event in completed_command("done-command", CommandOutcome::Succeeded) {
                output.render(&event).unwrap();
            }
            output
                .render(&InterpreterEvent::ShellCommand(String::from(
                    "unfinished-command",
                )))
                .unwrap();
            output.finish_turn(completion).unwrap();
            output.flush().unwrap();
            let (trace, artifact) = output.into_inner().unwrap();
            let trace = screen(&trace);
            assert_eq!(
                trace.matches("✓ ran · $ done-command").count(),
                1,
                "{trace}"
            );
            assert!(!trace.contains("unfinished-command"), "{trace}");
            assert!(!trace.contains("running"), "{trace}");
            assert!(artifact.is_empty());
        }
    }

    #[test]
    fn child_turn_started_selects_the_same_compact_shell_presentation() {
        use crate::interpreter::CommandOutcome;
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Ansi,
            AnswerPlacement::Inline,
        );
        output
            .render(&InterpreterEvent::TurnStarted {
                turn: 12,
                input: String::from("task"),
            })
            .unwrap();
        for event in completed_command("false", CommandOutcome::Failed) {
            output.render(&event).unwrap();
        }
        output
            .render(&InterpreterEvent::AssistantText(String::from("Recovered")))
            .unwrap();
        output.finish_turn(TurnOutcome::Succeeded).unwrap();
        let (trace, artifact) = output.into_inner().unwrap();
        let trace = screen(&trace);
        assert!(
            trace.contains("   ✗ failed · $ false\n\n     Recovered"),
            "{trace}"
        );
        assert!(!trace.contains("private captured evidence"), "{trace}");
        assert!(artifact.is_empty());
    }

    #[test]
    fn redirected_shell_streams_omit_intermediate_commentary() {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Plain,
            AnswerPlacement::Stream,
        );
        output.begin_submission(1).unwrap();
        output
            .render(&InterpreterEvent::AssistantDelta(String::from(
                "I'll inspect it.",
            )))
            .unwrap();
        output
            .render(&InterpreterEvent::ShellCommand(String::from(
                "cat summary.md",
            )))
            .unwrap();
        output
            .render(&InterpreterEvent::AssistantDelta(String::from(
                "# Résumé\n\nRevised text.\n",
            )))
            .unwrap();
        output.finish_turn(TurnOutcome::Succeeded).unwrap();
        let (trace, artifact) = output.into_inner().unwrap();
        let trace = String::from_utf8(trace).unwrap();
        assert_eq!(artifact, b"# R\xc3\xa9sum\xc3\xa9\n\nRevised text.\n");
        assert!(!trace.contains("I'll inspect it."), "{trace:?}");
        assert!(trace.contains("$ cat summary.md"), "{trace:?}");
        assert!(!trace.contains("Revised text."), "{trace:?}");
        assert!(!trace.contains('\u{1b}'), "{trace:?}");
        assert!(trace.ends_with("\n\n"), "{trace:?}");
    }

    #[test]
    fn shell_activity_omits_intermediate_assistant_messages() {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Ansi,
            AnswerPlacement::Stream,
        );
        output.begin_submission(1).unwrap();
        for event in [
            InterpreterEvent::AssistantText(String::from("I'll inspect it.")),
            InterpreterEvent::ShellCommand(String::from("cat summary.md")),
            InterpreterEvent::Activity(crate::interpreter::InterpreterActivity {
                kind: crate::interpreter::ActivityKind::Running,
                elapsed_millis: 1_000,
            }),
            InterpreterEvent::AssistantDelta(String::from("I'll check ")),
            InterpreterEvent::AssistantDelta(String::from("the length.")),
            InterpreterEvent::ShellCommand(String::from("wc summary.md")),
            InterpreterEvent::AssistantText(String::from("Final artifact")),
        ] {
            output.render(&event).unwrap();
        }
        output.finish_turn(TurnOutcome::Succeeded).unwrap();
        let (trace, artifact) = output.into_inner().unwrap();
        let trace = String::from_utf8(trace).unwrap();
        assert_eq!(artifact, b"Final artifact");
        assert!(!trace.contains("I'll inspect it."), "{trace:?}");
        assert!(!trace.contains("I'll check"), "{trace:?}");
        assert!(!trace.contains("the length."), "{trace:?}");
        assert!(trace.contains("$ cat summary.md"), "{trace:?}");
        assert!(trace.contains("$ wc summary.md"), "{trace:?}");
        assert!(trace.contains("\r\x1b[2K"), "{trace:?}");
        assert!(!trace.contains("Final artifact"), "{trace:?}");
    }

    #[test]
    fn shell_streams_style_activity_but_not_artifacts() {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Ansi,
            AnswerPlacement::Stream,
        );
        output.begin_submission(1).unwrap();
        output
            .render(&InterpreterEvent::Activity(
                crate::interpreter::InterpreterActivity {
                    kind: crate::interpreter::ActivityKind::Thinking { attempt: 1 },
                    elapsed_millis: 0,
                },
            ))
            .unwrap();
        output
            .render(&InterpreterEvent::AssistantText(String::from(
                "Checking the file.",
            )))
            .unwrap();
        output
            .render(&InterpreterEvent::ShellCommand(String::from("cat file")))
            .unwrap();
        output
            .render(&InterpreterEvent::AssistantText(String::from("answer")))
            .unwrap();
        output.finish_turn(TurnOutcome::Succeeded).unwrap();
        let (trace, artifact) = output.into_inner().unwrap();
        let trace = String::from_utf8(trace).unwrap();
        assert!(trace.contains("thinking"), "{trace:?}");
        assert!(trace.contains('\u{1b}'), "{trace:?}");
        assert!(!trace.contains("Checking the file."), "{trace:?}");
        assert!(trace.contains("$ cat file"), "{trace:?}");
        assert!(trace.ends_with("\n\n"), "{trace:?}");
        assert!(!trace.contains("for details"), "{trace:?}");
        assert_eq!(artifact, b"answer");
    }

    #[test]
    fn shell_artifacts_keep_exact_bytes_without_completion_bookkeeping() {
        for artifact in ["no-newline", "", "line one\nline two\n"] {
            let mut output = ShellOutput::new(
                Vec::new(),
                Vec::new(),
                1,
                crate::ui::OutputStyle::Plain,
                AnswerPlacement::Stream,
            );
            output.begin_submission(1).unwrap();
            output
                .render(&InterpreterEvent::AssistantText(artifact.to_owned()))
                .unwrap();
            output.finish_turn(TurnOutcome::Succeeded).unwrap();
            let (trace, answer) = output.into_inner().unwrap();
            assert_eq!(answer, artifact.as_bytes());
            let trace = String::from_utf8(trace).unwrap();
            assert!(!trace.contains("completed:"));
            assert!(!trace.contains("Artifacts:"));
            assert!(!trace.contains("Verification"));
            assert!(trace.ends_with("\n\n"));
        }
    }

    #[test]
    fn final_shell_answer_uses_indented_stderr_only_when_both_streams_are_terminals() {
        for (stdout_terminal, stderr_terminal, stderr_style) in [
            (true, true, crate::ui::OutputStyle::Ansi),
            (true, true, crate::ui::OutputStyle::Plain),
            (true, false, crate::ui::OutputStyle::Plain),
            (false, true, crate::ui::OutputStyle::Ansi),
            (false, false, crate::ui::OutputStyle::Plain),
        ] {
            let mut output = ShellOutput::new(
                Vec::new(),
                Vec::new(),
                1,
                stderr_style,
                AnswerPlacement::for_streams(stdout_terminal, stderr_terminal),
            );
            output.begin_submission(1).unwrap();
            let answer = "First line\n\nDeuxième line";
            output
                .render(&InterpreterEvent::AssistantText(String::from(
                    "I'll inspect it.",
                )))
                .unwrap();
            output
                .render(&InterpreterEvent::ShellCommand(String::from("cat file")))
                .unwrap();
            output
                .render(&InterpreterEvent::AssistantText(answer.to_owned()))
                .unwrap();
            output.finish_turn(TurnOutcome::Succeeded).unwrap();
            let (trace, artifact) = output.into_inner().unwrap();
            let trace = String::from_utf8(trace).unwrap();
            assert!(!trace.contains("I'll inspect it."), "{trace:?}");
            if stdout_terminal && stderr_terminal {
                assert!(artifact.is_empty());
                assert!(
                    trace.contains("    First line\n    \n    Deuxième line\n"),
                    "{trace:?}"
                );
                assert_eq!(trace.matches("First line").count(), 1);
            } else {
                assert_eq!(artifact, answer.as_bytes());
                assert!(!trace.contains("First line"), "{trace:?}");
            }
            assert!(!trace.contains("completed:"));
            assert!(!trace.contains("Verification"));
            assert!(trace.ends_with("\n\n"));
        }
    }

    #[test]
    fn failed_shell_turn_drops_unfinished_answer_and_keeps_the_error() {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Plain,
            AnswerPlacement::Stream,
        );
        output.begin_submission(1).unwrap();
        output
            .render(&InterpreterEvent::AssistantDelta(String::from(
                "unfinished",
            )))
            .unwrap();
        output
            .render(&InterpreterEvent::Error(String::from(
                "provider disconnected",
            )))
            .unwrap();
        output.finish_turn(TurnOutcome::Failed).unwrap();
        let (trace, artifact) = output.into_inner().unwrap();
        let trace = String::from_utf8(trace).unwrap();
        assert!(!trace.contains("unfinished"));
        assert!(trace.contains("provider disconnected"));
        assert!(artifact.is_empty());
    }

    #[test]
    fn blocked_shell_turn_reports_the_reason_without_an_artifact_or_failed_status() {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Plain,
            AnswerPlacement::Stream,
        );
        output.begin_submission(1).unwrap();
        output
            .render(&InterpreterEvent::Notice(String::from(
                "An external decision is needed.",
            )))
            .unwrap();
        output.finish_turn(TurnOutcome::Blocked).unwrap();
        let (trace, artifact) = output.into_inner().unwrap();
        let trace = String::from_utf8(trace).unwrap();
        assert!(trace.contains("An external decision is needed."));
        assert!(!trace.contains("Verification"));
        assert!(trace.contains("○ blocked after "));
        assert!(!trace.contains('✗'));
        assert!(trace.ends_with("\n\n"));
        assert!(artifact.is_empty());
    }

    #[test]
    fn shell_streams_reject_oversized_artifacts_without_truncating() {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Plain,
            AnswerPlacement::Stream,
        );
        output.begin_submission(1).unwrap();
        let error = output
            .render(&InterpreterEvent::AssistantDelta(
                "x".repeat(MAX_ASSISTANT_BYTES + 1),
            ))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        let (_trace, artifact) = output.into_inner().unwrap();
        assert!(artifact.is_empty());
    }
}
