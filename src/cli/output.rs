//! Routes interpreter events to a person, a pipe, or a JSON-lines consumer.
//!
//! A pipe receives only the final assistant answer on stdout; everything the
//! agent did on the way is narrated on stderr through the plain renderer so
//! scripts can capture the answer without losing the trace.

use std::io::{self, IsTerminal, Write};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::stat::{SFlag, fstat};

use serde_json::{Value, json};

use crate::interpreter::{
    ActivityKind, CommandOutcome, InterpreterActivity, InterpreterError, InterpreterEvent,
    InterpreterOutcome, InterpreterRequest, SessionHost, TurnOutcome,
};
use crate::ui::line::{
    DetailHint, HumanTurnPresenter, OutputStyle, PresentationMode, ReplRenderer,
};

use super::CliError;

pub(super) enum CliOutput {
    Human(HumanTurnPresenter<io::Stdout>),
    Shell(ShellOutput<io::Stderr, io::Stdout>),
    Job(ShellOutput<JobOutput<io::Stderr>, JobOutput<io::Stdout>>),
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
                HumanTurnPresenter::new(stdout, turn, style)
                    .with_terminal(&io::stdout(), Arc::default())
                    .with_detail_hint(hint),
            );
        }
        Self::Raw {
            trace: ReplRenderer::new(io::stderr(), turn, OutputStyle::Plain),
            assistant: String::new(),
        }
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
                JobOutput(stderr, "ANSI_CAPTURE_STDERR", Arc::clone(&invalidated)),
                JobOutput(stdout, "ANSI_CAPTURE_STDOUT", Arc::clone(&invalidated)),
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
            Self::Shell(output) => output.begin_submission(turn),
            Self::Job(output) => output.begin_submission(turn),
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
            Self::Shell(presenter) => {
                require_open_output(&io::stdout())?;
                require_open_output(&io::stderr())?;
                presenter.render(output)
            }
            Self::Job(presenter) => presenter.render(output),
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
            Self::Shell(output) => output.flush(),
            Self::Job(output) => output.flush(),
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
            Self::Shell(output) => output.finish_turn(completion),
            Self::Job(output) => output.finish_turn(completion),
            Self::Raw {
                trace,
                assistant: _assistant,
            } => trace.flush(),
            Self::Json => io::stdout().flush(),
        }
    }
}

const MAX_ASSISTANT_BYTES: usize = 1024 * 1024;

pub(super) struct JobOutput<W>(W, &'static str, Arc<AtomicBool>);

impl<W: Write + IsTerminal + AsFd> Write for JobOutput<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if super::entry::background_process() {
            if self.0.is_terminal() {
                self.2.store(true, Ordering::SeqCst);
                return Ok(bytes.len());
            }
            if let Ok(path) = std::env::var(self.1)
                && let Ok(capture) = std::fs::File::open(path)
                && let (Ok(capture), Ok(output)) = (fstat(&capture), fstat(&self.0))
                && capture.st_dev == output.st_dev
                && capture.st_ino == output.st_ino
            {
                return Ok(bytes.len());
            }
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Keeps generated artifacts composable while the shell displays agent activity.
pub(super) struct ShellOutput<T, W> {
    trace: HumanTurnPresenter<T>,
    writer: W,
    assistant: String,
    terminal_answer: bool,
}

impl<T: Write, W: Write> ShellOutput<T, W> {
    fn new(
        trace: T,
        writer: W,
        turn: u64,
        style: OutputStyle,
        stdout_terminal: bool,
        stderr_terminal: bool,
    ) -> Self {
        Self {
            trace: HumanTurnPresenter::new(trace, turn, style)
                .with_detail_hint(DetailHint::Omitted)
                .with_durable_plain_activity(),
            writer,
            assistant: String::new(),
            terminal_answer: stdout_terminal && stderr_terminal,
        }
    }

    fn with_terminal(mut self, stream: &impl AsFd, invalidated: Arc<AtomicBool>) -> Self {
        self.trace = self.trace.with_terminal(stream, invalidated);
        self
    }

    fn begin_submission(&mut self, turn: u64) -> io::Result<()> {
        self.assistant.clear();
        self.trace
            .begin_submission(turn, PresentationMode::CompactAgentTurn)
    }

    fn render(&mut self, event: &InterpreterEvent) -> io::Result<()> {
        match event {
            InterpreterEvent::TurnStarted {
                turn,
                input: _input,
            } => self.begin_submission(*turn),
            InterpreterEvent::AssistantText(text) => {
                self.assistant.clear();
                self.append(text)
            }
            InterpreterEvent::AssistantDelta(text) => self.append(text),
            InterpreterEvent::ShellCommand(_)
            | InterpreterEvent::FileEdited(_)
            | InterpreterEvent::ActionStarted(_)
            | InterpreterEvent::Status(_)
            | InterpreterEvent::Inspection(_) => {
                self.assistant.clear();
                self.trace.render(event)
            }
            InterpreterEvent::ActionFinished(_)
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
            | InterpreterEvent::Error(_) => self.trace.render(event),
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

    fn finish_turn(&mut self, completion: TurnOutcome) -> io::Result<()> {
        self.trace.retain_completed_activity()?;
        let needs_separator = match completion {
            TurnOutcome::Succeeded => {
                !self.terminal_answer
                    && !self.assistant.is_empty()
                    && !self.assistant.ends_with('\n')
            }
            TurnOutcome::Failed | TurnOutcome::Blocked | TurnOutcome::Cancelled => false,
        };
        match completion {
            TurnOutcome::Succeeded => {
                if self.terminal_answer {
                    if !self.assistant.is_empty() {
                        self.trace.render_shell_answer(&self.assistant)?;
                    }
                } else {
                    self.writer.write_all(self.assistant.as_bytes())?;
                }
            }
            TurnOutcome::Failed | TurnOutcome::Blocked | TurnOutcome::Cancelled => {}
        }
        self.assistant.clear();
        self.writer.flush()?;
        if needs_separator {
            self.trace.blank_line()?;
        }
        self.trace.finish_turn(completion)?;
        self.trace.blank_line()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.trace.flush()?;
        self.writer.flush()
    }

    #[cfg(test)]
    fn into_inner(self) -> io::Result<(T, W)> {
        Ok((self.trace.into_inner()?, self.writer))
    }
}

fn require_open_output(stream: &impl AsFd) -> io::Result<()> {
    let metadata = fstat(stream).map_err(|error| match error {
        nix::errno::Errno::EBADF => {
            io::Error::new(io::ErrorKind::BrokenPipe, "output stream closed")
        }
        error => io::Error::from_raw_os_error(error as i32),
    })?;
    let kind = SFlag::from_bits_truncate(metadata.st_mode & SFlag::S_IFMT.bits());
    if kind != SFlag::S_IFIFO && kind != SFlag::S_IFSOCK {
        return Ok(());
    }
    let mut descriptors = [PollFd::new(stream.as_fd(), PollFlags::POLLOUT)];
    match poll(&mut descriptors, 0_u8) {
        Ok(_ready) => {}
        Err(nix::errno::Errno::EINTR) => return Ok(()),
        Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
    }
    let flags = descriptors[0].revents().unwrap_or_else(PollFlags::empty);
    if flags.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "output stream closed",
        ));
    }
    Ok(())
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
        MAX_ASSISTANT_BYTES, PresentationMode, ShellOutput, TurnOutcome, presentation_mode,
        runtime_output_value, turn_outcome,
    };
    use crate::interpreter::{
        ActionSummary, InterpreterCommand, InterpreterError, InterpreterEvent, InterpreterOutcome,
        InterpreterRequest, ShellInput,
    };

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
                crate::ui::line::OutputStyle::Ansi,
                terminal_answer,
                true,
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
                crate::ui::line::OutputStyle::Ansi,
                true,
                true,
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
    fn job_turn_started_selects_the_same_compact_shell_presentation() {
        use crate::interpreter::CommandOutcome;
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::line::OutputStyle::Ansi,
            true,
            true,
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
            crate::ui::line::OutputStyle::Plain,
            false,
            false,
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
            crate::ui::line::OutputStyle::Ansi,
            false,
            false,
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
            crate::ui::line::OutputStyle::Ansi,
            false,
            false,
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
                crate::ui::line::OutputStyle::Plain,
                false,
                false,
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
            (true, true, crate::ui::line::OutputStyle::Ansi),
            (true, true, crate::ui::line::OutputStyle::Plain),
            (true, false, crate::ui::line::OutputStyle::Plain),
            (false, true, crate::ui::line::OutputStyle::Ansi),
            (false, false, crate::ui::line::OutputStyle::Plain),
        ] {
            let mut output = ShellOutput::new(
                Vec::new(),
                Vec::new(),
                1,
                stderr_style,
                stdout_terminal,
                stderr_terminal,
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
            crate::ui::line::OutputStyle::Plain,
            false,
            false,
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
            crate::ui::line::OutputStyle::Plain,
            false,
            false,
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
    fn null_device_and_regular_file_are_valid_output_streams() {
        let null = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        super::require_open_output(&null).unwrap();
        let file = tempfile::tempfile().unwrap();
        super::require_open_output(&file).unwrap();
    }

    #[test]
    fn disconnected_output_is_detected_before_writing_an_answer() {
        let (consumer, output) = nix::unistd::pipe().unwrap();
        super::require_open_output(&output).unwrap();
        drop(consumer);
        assert_eq!(
            super::require_open_output(&output).unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn shell_streams_reject_oversized_artifacts_without_truncating() {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::line::OutputStyle::Plain,
            false,
            false,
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
            let mut output = super::CliOutput::Raw {
                trace: crate::ui::line::ReplRenderer::new(
                    std::io::stderr(),
                    1,
                    crate::ui::line::OutputStyle::Plain,
                ),
                assistant: String::new(),
            };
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
