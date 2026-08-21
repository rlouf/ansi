//! Renders structured runtime output beneath a numbered prompt.

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

pub(crate) const DEFAULT_COMMAND_COLUMNS: usize = 120;

/// Classifies the process outcome shown in a compact command result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CommandOutcome {
    /// Indicates a process that returned exit code zero.
    Succeeded,
    /// Indicates a process that returned a nonzero exit code.
    Failed,
    /// Indicates a process terminated after exceeding its deadline.
    TimedOut,
    /// Indicates a process terminated without an exit code.
    Signalled,
}

/// Summarizes one command while leaving complete output in semantic state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommandResult {
    /// Stores the classified process outcome.
    pub outcome: CommandOutcome,
    /// Stores the process exit code when one was available.
    pub exit_code: Option<i32>,
    /// Stores wall-clock execution time in milliseconds.
    pub duration_millis: u64,
    /// Stores the number of lines retained by the semantic observation.
    pub captured_lines: usize,
    /// Reports whether either output stream exceeded its capture bound.
    pub capture_truncated: bool,
    /// Stores a deterministic bounded excerpt for the default transcript.
    pub excerpt: Vec<String>,
}

impl CommandResult {
    /// Renders the compact outcome and evidence shown beneath a command.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::repl::{CommandOutcome, CommandResult};
    ///
    /// let result = CommandResult {
    ///     outcome: CommandOutcome::Failed,
    ///     exit_code: Some(1),
    ///     duration_millis: 2_000,
    ///     captured_lines: 12,
    ///     capture_truncated: false,
    ///     excerpt: vec!["error: failed".to_owned()],
    /// };
    /// assert!(result.rendered().starts_with("failed · exit 1 · 2s"));
    /// ```
    #[must_use]
    pub fn rendered(&self) -> String {
        let mut rendered = self.summary();
        for line in &self.excerpt {
            rendered.push('\n');
            rendered.push_str(line);
        }
        rendered
    }

    pub(crate) fn summary(&self) -> String {
        let mut segments = vec![match self.outcome {
            CommandOutcome::Succeeded => String::from("succeeded"),
            CommandOutcome::Failed => String::from("failed"),
            CommandOutcome::TimedOut => String::from("timed out"),
            CommandOutcome::Signalled => String::from("terminated by signal"),
        }];
        if self.outcome == CommandOutcome::Failed
            && let Some(exit_code) = self.exit_code
        {
            segments.push(format!("exit {exit_code}"));
        }
        segments.push(format_duration(self.duration_millis));
        if self.captured_lines != 0 {
            let noun = if self.captured_lines == 1 {
                "line"
            } else {
                "lines"
            };
            segments.push(format!("{} {noun} captured", self.captured_lines));
        }
        if self.capture_truncated {
            segments.push(String::from("capture truncated"));
        }
        segments.join(" · ")
    }
}

/// Identifies the transient operation currently occupying the agent runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ActivityKind {
    /// Indicates a provider request awaiting a model response.
    Thinking {
        /// Identifies the provider attempt within the current model turn.
        attempt: usize,
    },
    /// Indicates a canonical action or custom capability currently executing.
    Running,
}

/// Reports elapsed time for one transient runtime operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReplActivity {
    /// Identifies the current runtime phase.
    pub kind: ActivityKind,
    /// Stores elapsed wall-clock time in milliseconds.
    pub elapsed_millis: u64,
}

impl ReplActivity {
    fn rendered(self) -> String {
        let label = match self.kind {
            ActivityKind::Thinking { attempt: 1 } => String::from("thinking"),
            ActivityKind::Thinking { attempt } => format!("thinking · attempt {attempt}"),
            ActivityKind::Running => String::from("running"),
        };
        if self.elapsed_millis < 1_000 {
            return format!("◌ {label}…");
        }
        format!("◌ {label} · {}s", self.elapsed_millis / 1_000)
    }
}

/// Represents structured output emitted by the enclosing runtime.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReplOutput {
    /// Renders a complete assistant message.
    AssistantText(String),
    /// Appends a streamed fragment of an assistant message.
    AssistantDelta(String),
    /// Renders a shell command without executing it.
    ShellCommand(String),
    /// Renders output produced by the most recent command.
    CommandOutput(String),
    /// Renders one compact completed-command outcome.
    CommandResult(CommandResult),
    /// Updates transient model or action activity without entering history.
    Activity(ReplActivity),
    /// Clears one transient activity and exposes its final timing to monitors.
    ActivityFinished(ReplActivity),
    /// Renders a compact file-edit notification.
    FileEdited(PathBuf),
    /// Renders a low-emphasis runtime status.
    Status(String),
    /// Renders a host notice.
    Notice(String),
    /// Renders a distinguishable error.
    Error(String),
}

/// Selects whether the renderer emits ANSI styling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputStyle {
    /// Emits deterministic text without ANSI escape sequences.
    Plain,
    /// Emits restrained ANSI styling for tool activity and errors.
    Ansi,
}

impl OutputStyle {
    /// Detects styling support from a terminal stream.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::repl::OutputStyle;
    ///
    /// let style = OutputStyle::detect(&std::io::stdout());
    /// let _ = style;
    /// ```
    #[must_use]
    pub fn detect(stream: &impl IsTerminal) -> Self {
        if stream.is_terminal() {
            Self::Ansi
        } else {
            Self::Plain
        }
    }
}

/// Renders runtime output beneath one numbered prompt.
pub struct ReplRenderer<W> {
    writer: W,
    style: OutputStyle,
    turn: u64,
    stream_open: bool,
    stream_at_line_start: bool,
    output_started: bool,
    output_kind: Option<OutputKind>,
    transient_rows: usize,
}

impl<W: Write> ReplRenderer<W> {
    /// Creates a renderer for a turn and output style.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::repl::{OutputStyle, ReplOutput, ReplRenderer};
    ///
    /// let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    /// renderer.render(&ReplOutput::AssistantText("Done.".into()))?;
    /// assert_eq!(renderer.into_inner()?, b"\n   Done.\n");
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn new(writer: W, turn: u64, style: OutputStyle) -> Self {
        Self {
            writer,
            style,
            turn,
            stream_open: false,
            stream_at_line_start: true,
            output_started: false,
            output_kind: None,
            transient_rows: 0,
        }
    }

    /// Updates the turn used to calculate hanging indentation.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a pending streamed message cannot be finished.
    pub fn set_turn(&mut self, turn: u64) -> io::Result<()> {
        self.clear_activity()?;
        self.finish_stream()?;
        self.turn = turn;
        self.output_started = false;
        self.output_kind = None;
        Ok(())
    }

    /// Renders one structured runtime event.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the underlying writer fails.
    pub fn render(&mut self, output: &ReplOutput) -> io::Result<()> {
        match output {
            ReplOutput::Activity(activity) => return self.render_activity(*activity),
            ReplOutput::ActivityFinished(activity) => return self.finish_activity(*activity),
            ReplOutput::AssistantText(_)
            | ReplOutput::AssistantDelta(_)
            | ReplOutput::ShellCommand(_)
            | ReplOutput::CommandOutput(_)
            | ReplOutput::CommandResult(_)
            | ReplOutput::FileEdited(_)
            | ReplOutput::Status(_)
            | ReplOutput::Notice(_)
            | ReplOutput::Error(_) => {}
        }
        let replaces_activity = self.transient_rows != 0;
        self.clear_activity()?;
        let output_kind = match output {
            ReplOutput::AssistantText(_) | ReplOutput::AssistantDelta(_) => OutputKind::Assistant,
            ReplOutput::ShellCommand(_) => OutputKind::ShellCommand,
            ReplOutput::CommandOutput(_)
            | ReplOutput::CommandResult(_)
            | ReplOutput::FileEdited(_)
            | ReplOutput::Status(_)
            | ReplOutput::Notice(_)
            | ReplOutput::Error(_) => OutputKind::Action,
            ReplOutput::Activity(_activity) | ReplOutput::ActivityFinished(_activity) => {
                unreachable!("activity events return before output classification")
            }
        };
        self.begin_output(output_kind, replaces_activity)?;
        match output {
            ReplOutput::AssistantDelta(text) => self.render_delta(text),
            ReplOutput::AssistantText(text) => {
                self.finish_stream()?;
                self.render_block(text, LineKind::Assistant)
            }
            ReplOutput::ShellCommand(command) => {
                self.finish_stream()?;
                let width = self
                    .command_columns()
                    .saturating_sub(self.indentation().len() + 2);
                let command = command_preview(command, width);
                self.render_block(&format!("$ {command}"), LineKind::Tool)
            }
            ReplOutput::CommandOutput(output) => {
                self.finish_stream()?;
                self.render_block(output, LineKind::CommandOutput)
            }
            ReplOutput::CommandResult(result) => {
                self.finish_stream()?;
                self.render_block(&result.rendered(), LineKind::CommandOutput)
            }
            ReplOutput::FileEdited(path) => {
                self.finish_stream()?;
                self.render_block(&format!("> edited {}", path.display()), LineKind::Tool)
            }
            ReplOutput::Status(status) => {
                self.finish_stream()?;
                self.render_block(status, LineKind::Tool)
            }
            ReplOutput::Notice(notice) => {
                self.finish_stream()?;
                self.render_block(notice, LineKind::Notice)
            }
            ReplOutput::Error(error) => {
                self.finish_stream()?;
                self.render_block(&format!("error: {error}"), LineKind::Error)
            }
            ReplOutput::Activity(_activity) | ReplOutput::ActivityFinished(_activity) => {
                unreachable!("activity events return before durable rendering")
            }
        }?;
        self.writer.flush()
    }

    pub(crate) fn render_transient_stack(&mut self, lines: &[String]) -> io::Result<()> {
        self.render_transient_stack_with_kind(lines, ActivityKind::Running)
    }

    fn render_transient_stack_with_kind(
        &mut self,
        lines: &[String],
        kind: ActivityKind,
    ) -> io::Result<()> {
        if self.style == OutputStyle::Plain {
            return Ok(());
        }
        self.finish_stream()?;
        if self.transient_rows == 0 && !lines.is_empty() {
            self.begin_activity(kind)?;
        }
        let replacing = self.transient_rows != 0;
        self.clear_activity()?;
        if lines.is_empty() {
            return self.writer.flush();
        }
        let indentation = self.indentation();
        let width = self
            .command_columns()
            .saturating_sub(indentation.len())
            .saturating_sub(1);
        for (index, line) in lines.iter().enumerate() {
            if index != 0 {
                self.writer.write_all(b"\r\n")?;
            }
            let line = command_preview(line, width);
            if index == 0 && replacing {
                write!(self.writer, "\x1b[2m{indentation}{line}\x1b[0m")?;
            } else {
                write!(self.writer, "\r\x1b[2K\x1b[2m{indentation}{line}\x1b[0m")?;
            }
        }
        self.transient_rows = lines.len();
        self.writer.flush()
    }

    /// Finishes any streamed line and flushes the writer.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the underlying writer fails.
    pub fn flush(&mut self) -> io::Result<()> {
        self.clear_activity()?;
        self.finish_stream()?;
        self.writer.flush()
    }

    /// Finishes pending streamed text and returns the underlying writer.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the pending streamed line cannot be finished.
    pub fn into_inner(mut self) -> io::Result<W> {
        self.clear_activity()?;
        self.finish_stream()?;
        Ok(self.writer)
    }

    fn indentation(&self) -> String {
        " ".repeat(self.turn.to_string().len() + 1)
    }

    fn command_columns(&self) -> usize {
        match self.style {
            OutputStyle::Plain => DEFAULT_COMMAND_COLUMNS,
            OutputStyle::Ansi => match crossterm::terminal::size() {
                Ok((columns, _rows)) => usize::from(columns),
                Err(_error) => DEFAULT_COMMAND_COLUMNS,
            },
        }
    }

    fn begin_output(&mut self, output_kind: OutputKind, replaces_activity: bool) -> io::Result<()> {
        if !self.output_started {
            self.writer.write_all(b"\n")?;
            self.output_started = true;
        } else if !replaces_activity {
            match (self.output_kind, output_kind) {
                (None, OutputKind::ShellCommand)
                | (Some(OutputKind::Action), OutputKind::ShellCommand)
                | (Some(OutputKind::Assistant), OutputKind::ShellCommand)
                | (Some(OutputKind::ShellCommand), OutputKind::ShellCommand)
                | (Some(OutputKind::Action), OutputKind::Assistant)
                | (Some(OutputKind::ShellCommand), OutputKind::Assistant)
                | (Some(OutputKind::Assistant), OutputKind::Action) => {
                    self.writer.write_all(b"\n")?;
                }
                (None, OutputKind::Action)
                | (None, OutputKind::Assistant)
                | (Some(OutputKind::Action), OutputKind::Action)
                | (Some(OutputKind::Assistant), OutputKind::Assistant)
                | (Some(OutputKind::ShellCommand), OutputKind::Action) => {}
            }
        }
        self.output_kind = Some(output_kind);
        Ok(())
    }

    fn begin_activity(&mut self, kind: ActivityKind) -> io::Result<()> {
        if !self.output_started {
            self.writer.write_all(b"\n")?;
            self.output_started = true;
            return Ok(());
        }
        match (kind, self.output_kind) {
            (ActivityKind::Thinking { attempt: _ }, Some(OutputKind::Action))
            | (ActivityKind::Thinking { attempt: _ }, Some(OutputKind::Assistant))
            | (ActivityKind::Thinking { attempt: _ }, Some(OutputKind::ShellCommand)) => {
                self.writer.write_all(b"\n")?;
            }
            (ActivityKind::Thinking { attempt: _ }, None)
            | (ActivityKind::Running, None)
            | (ActivityKind::Running, Some(OutputKind::Action))
            | (ActivityKind::Running, Some(OutputKind::Assistant))
            | (ActivityKind::Running, Some(OutputKind::ShellCommand)) => {}
        }
        Ok(())
    }

    fn render_activity(&mut self, activity: ReplActivity) -> io::Result<()> {
        self.draw_activity(activity)
    }

    fn finish_activity(&mut self, activity: ReplActivity) -> io::Result<()> {
        if self.style == OutputStyle::Plain || self.transient_rows == 0 {
            return Ok(());
        }
        self.draw_activity(activity)
    }

    fn draw_activity(&mut self, activity: ReplActivity) -> io::Result<()> {
        self.render_transient_stack_with_kind(&[activity.rendered()], activity.kind)
    }

    fn clear_activity(&mut self) -> io::Result<()> {
        if self.transient_rows == 0 {
            return Ok(());
        }
        for row in 0..self.transient_rows {
            self.writer.write_all(b"\r\x1b[2K")?;
            if row + 1 != self.transient_rows {
                self.writer.write_all(b"\x1b[1A")?;
            }
        }
        self.transient_rows = 0;
        Ok(())
    }

    fn render_delta(&mut self, text: &str) -> io::Result<()> {
        self.stream_open = true;
        let indentation = self.indentation();
        for character in text.chars() {
            if self.stream_at_line_start {
                self.writer.write_all(indentation.as_bytes())?;
                self.stream_at_line_start = false;
            }
            write!(self.writer, "{character}")?;
            if character == '\n' {
                self.stream_at_line_start = true;
            }
        }
        self.writer.flush()
    }

    fn finish_stream(&mut self) -> io::Result<()> {
        if self.stream_open && !self.stream_at_line_start {
            self.writer.write_all(b"\n")?;
        }
        self.stream_open = false;
        self.stream_at_line_start = true;
        Ok(())
    }

    fn render_block(&mut self, text: &str, kind: LineKind) -> io::Result<()> {
        let indentation = self.indentation();
        let indentation = match kind {
            LineKind::CommandOutput => format!("{indentation}  "),
            LineKind::Assistant | LineKind::Tool | LineKind::Notice | LineKind::Error => {
                indentation
            }
        };

        if text.is_empty() {
            return self.render_line(&indentation, "", kind);
        }

        for line in text.split_inclusive('\n') {
            let line = line.strip_suffix('\n').unwrap_or(line);
            self.render_line(&indentation, line, kind)?;
        }
        Ok(())
    }

    fn render_line(&mut self, indentation: &str, line: &str, kind: LineKind) -> io::Result<()> {
        let escape = match (self.style, kind) {
            (OutputStyle::Ansi, LineKind::Tool | LineKind::CommandOutput) => Some("\x1b[2m"),
            (OutputStyle::Ansi, LineKind::Notice) => Some("\x1b[36m"),
            (OutputStyle::Ansi, LineKind::Error) => Some("\x1b[31m"),
            (OutputStyle::Ansi, LineKind::Assistant)
            | (OutputStyle::Plain, LineKind::Assistant)
            | (OutputStyle::Plain, LineKind::Tool)
            | (OutputStyle::Plain, LineKind::CommandOutput)
            | (OutputStyle::Plain, LineKind::Notice)
            | (OutputStyle::Plain, LineKind::Error) => None,
        };
        if let Some(escape) = escape {
            writeln!(self.writer, "{escape}{indentation}{line}\x1b[0m")
        } else {
            writeln!(self.writer, "{indentation}{line}")
        }
    }
}

#[derive(Clone, Copy)]
enum LineKind {
    Assistant,
    Tool,
    CommandOutput,
    Notice,
    Error,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OutputKind {
    Action,
    Assistant,
    ShellCommand,
}

pub(crate) fn format_duration(duration_millis: u64) -> String {
    if duration_millis < 1_000 {
        return format!("{duration_millis}ms");
    }
    let seconds = duration_millis.saturating_add(500) / 1_000;
    format!("{seconds}s")
}

pub(crate) fn command_preview(command: &str, width: usize) -> String {
    let mut line_count = 0;
    for _line in command.lines() {
        line_count += 1;
    }
    if line_count == 0 {
        line_count = 1;
    }
    if line_count != 1 {
        let first_line = match command.split_once('\n') {
            Some((first_line, _remaining)) => first_line,
            None => command,
        };
        let first_line = display_command_line(first_line);
        let suffix = format!(" … · {line_count} lines");
        return prefix_with_suffix(&first_line, &suffix, width);
    }

    let command = display_command_line(command);
    if command.width() <= width {
        return command;
    }
    let marker = " … ";
    if marker.width() >= width {
        return take_prefix("…", width);
    }
    let content_width = width - marker.width();
    let tail_width = content_width / 3;
    let head_width = content_width - tail_width;
    let head = take_prefix(&command, head_width);
    let head = head.trim_end();
    let tail = take_suffix(&command, tail_width);
    let tail = tail.trim_start();
    format!("{head}{marker}{tail}")
}

fn display_command_line(command: &str) -> String {
    let mut displayed = String::new();
    for character in command.chars() {
        match character {
            '\r' | '\n' => {}
            '\t' => displayed.push_str("    "),
            _character => displayed.push(character),
        }
    }
    displayed
}

fn prefix_with_suffix(text: &str, suffix: &str, width: usize) -> String {
    if text.width().saturating_add(suffix.width()) <= width {
        return format!("{text}{suffix}");
    }
    if suffix.width() >= width {
        return take_prefix(suffix.trim_start(), width);
    }
    let text = take_prefix(text, width - suffix.width());
    let text = text.trim_end();
    format!("{text}{suffix}")
}

fn take_prefix(text: &str, width: usize) -> String {
    let mut prefix = String::new();
    let mut used = 0_usize;
    for character in text.chars() {
        let character_width = character.width().unwrap_or(0);
        if used.saturating_add(character_width) > width {
            break;
        }
        prefix.push(character);
        used += character_width;
    }
    prefix
}

fn take_suffix(text: &str, width: usize) -> String {
    let mut suffix = Vec::new();
    let mut used = 0_usize;
    for character in text.chars().rev() {
        let character_width = character.width().unwrap_or(0);
        if used.saturating_add(character_width) > width {
            break;
        }
        suffix.push(character);
        used += character_width;
    }
    suffix.reverse();
    let mut rendered = String::new();
    for character in suffix {
        rendered.push(character);
    }
    rendered
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr as _;

    use super::{OutputStyle, ReplOutput, ReplRenderer, command_preview};

    #[test]
    fn multiline_transient_stack_redraws_and_clears_every_row() {
        let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Ansi);
        renderer
            .render_transient_stack(&[
                String::from("✓ read src/parser.rs"),
                String::from("◌ thinking"),
            ])
            .unwrap();
        renderer
            .render_transient_stack(&[
                String::from("✓ read src/parser.rs"),
                String::from("✓ searched for parse_error"),
                String::from("◌ editing src/parser.rs"),
            ])
            .unwrap();
        renderer
            .render(&ReplOutput::AssistantDelta(String::from("Done.")))
            .unwrap();

        let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
        assert_eq!(
            output,
            concat!(
                "\n",
                "\r\x1b[2K\x1b[2m   ✓ read src/parser.rs\x1b[0m",
                "\r\n\r\x1b[2K\x1b[2m   ◌ thinking\x1b[0m",
                "\r\x1b[2K\x1b[1A\r\x1b[2K",
                "\x1b[2m   ✓ read src/parser.rs\x1b[0m",
                "\r\n\r\x1b[2K\x1b[2m   ✓ searched for parse_error\x1b[0m",
                "\r\n\r\x1b[2K\x1b[2m   ◌ editing src/parser.rs\x1b[0m",
                "\r\x1b[2K\x1b[1A\r\x1b[2K\x1b[1A\r\x1b[2K",
                "   Done.\n",
            )
        );
    }

    #[test]
    fn plain_multiline_transient_stack_is_silent() {
        let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
        renderer
            .render_transient_stack(&[
                String::from("✓ read src/parser.rs"),
                String::from("◌ thinking"),
            ])
            .unwrap();

        assert_eq!(renderer.into_inner().unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn multiline_transient_stack_shrinks_before_durable_output() {
        let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Ansi);
        renderer
            .render_transient_stack(&[
                String::from("✓ read one"),
                String::from("✓ read two"),
                String::from("✓ read three"),
                String::from("◌ thinking"),
            ])
            .unwrap();
        renderer
            .render_transient_stack(&[String::from("✓ read three"), String::from("◌ thinking")])
            .unwrap();
        renderer
            .render(&ReplOutput::AssistantDelta(String::from("Done.")))
            .unwrap();

        let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
        assert!(output.contains(concat!(
            "\r\x1b[2K\x1b[1A\r\x1b[2K\x1b[1A",
            "\r\x1b[2K\x1b[1A\r\x1b[2K",
            "\x1b[2m   ✓ read three\x1b[0m",
        )));
        assert!(output.ends_with(concat!("\r\x1b[2K\x1b[1A\r\x1b[2K", "   Done.\n",)));
    }

    #[test]
    fn short_command_preview_is_exact() {
        assert_eq!(command_preview("cargo test", 80), "cargo test");
    }

    #[test]
    fn long_command_preview_preserves_its_head_and_tail() {
        let command = "cargo test --workspace --all-features --package ansi --test repl_backend -- --nocapture";
        let preview = command_preview(command, 60);

        assert!(preview.width() <= 60);
        assert!(preview.starts_with("cargo test"));
        assert!(preview.ends_with("--nocapture"));
        assert!(!preview.contains("characters"));
        assert!(!preview.contains("--package ansi"));
    }

    #[test]
    fn multiline_command_preview_shows_its_shape() {
        let command = "python - <<'PY'\nprint('long script')\nPY";

        assert_eq!(command_preview(command, 80), "python - <<'PY' … · 3 lines");
    }

    #[test]
    fn trailing_newline_does_not_make_a_command_multiline() {
        assert_eq!(command_preview("cargo test\n", 80), "cargo test");
    }

    #[test]
    fn command_preview_obeys_unicode_display_width() {
        let command = "printf '界界界界界界界界界界界界界界界界界界界界'";
        let preview = command_preview(command, 32);

        assert!(preview.width() <= 32);
        assert!(preview.starts_with("printf"));
        assert!(preview.contains('…'));
        assert!(preview.contains('界'));
        assert!(preview.ends_with('\''));
    }
}
