//! Renders structured runtime output beneath a numbered prompt.

use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::interpreter::{ActivityKind, InterpreterActivity, InterpreterEvent};

use super::inspection::{error_line, file_edited_line, render_inspection, shell_command_line};

const DEFAULT_COMMAND_COLUMNS: usize = 120;

impl InterpreterActivity {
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

/// Selects terminal controls independently from color.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputStyle {
    /// Emits deterministic text without ANSI escape sequences.
    Plain,
    /// Emits restrained ANSI styling for tool activity and errors.
    Ansi,
    /// Keeps cursor movement and text attributes without emitting color.
    Monochrome,
}

impl OutputStyle {
    /// Detects styling support from a terminal stream.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::ui::OutputStyle;
    ///
    /// let style = OutputStyle::detect(&std::io::stdout());
    /// let _ = style;
    /// ```
    #[must_use]
    pub fn detect(stream: &impl IsTerminal) -> Self {
        Self::for_terminal(
            stream.is_terminal(),
            std::env::var_os("TERM").as_deref(),
            std::env::var_os("NO_COLOR").as_deref(),
        )
    }

    fn for_terminal(terminal: bool, term: Option<&OsStr>, no_color: Option<&OsStr>) -> Self {
        if !terminal || term == Some(OsStr::new("dumb")) {
            return Self::Plain;
        }
        if let Some(no_color) = no_color
            && !no_color.is_empty()
        {
            return Self::Monochrome;
        }
        Self::Ansi
    }

    const fn uses_cursor_controls(self) -> bool {
        match self {
            Self::Plain => false,
            Self::Ansi | Self::Monochrome => true,
        }
    }
}

struct Terminal {
    fd: OwnedFd,
    invalidated: Arc<AtomicBool>,
    registrations: Vec<signal_hook::SigId>,
    size: Option<(usize, usize)>,
}

impl Terminal {
    fn new(stream: &impl AsFd, invalidated: Arc<AtomicBool>) -> io::Result<Self> {
        let fd = stream.as_fd().try_clone_to_owned()?;
        let mut terminal = Self {
            fd,
            invalidated,
            registrations: Vec::new(),
            size: None,
        };
        for signal in [signal_hook::consts::SIGCONT, signal_hook::consts::SIGWINCH] {
            let registration =
                signal_hook::flag::register(signal, Arc::clone(&terminal.invalidated))?;
            terminal.registrations.push(registration);
        }
        terminal.size = terminal.read_size();
        Ok(terminal)
    }

    fn read_size(&self) -> Option<(usize, usize)> {
        let Ok(size) = rustix::termios::tcgetwinsize(&self.fd) else {
            return None;
        };
        if size.ws_col == 0 || size.ws_row == 0 {
            return None;
        }
        Some((usize::from(size.ws_col), usize::from(size.ws_row)))
    }

    fn refresh(&mut self) -> bool {
        let size = self.read_size();
        let invalidated = self.invalidated.swap(false, Ordering::SeqCst) || size != self.size;
        self.size = size;
        invalidated
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        for registration in self.registrations.drain(..) {
            signal_hook::low_level::unregister(registration);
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
    last_activity_rows: usize,
    terminal: Option<Terminal>,
    fresh_line: bool,
}

impl<W: Write> ReplRenderer<W> {
    /// Creates a renderer for a turn and output style.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::ui::{OutputStyle, InterpreterEvent, ReplRenderer};
    ///
    /// let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    /// renderer.render(&InterpreterEvent::AssistantText("Done.".into()))?;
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
            last_activity_rows: 0,
            terminal: None,
            fresh_line: false,
        }
    }

    /// Follows the output terminal without borrowing its descriptor from the caller.
    pub(super) fn with_terminal(
        mut self,
        stream: &impl AsFd,
        invalidated: Arc<AtomicBool>,
    ) -> Self {
        match Terminal::new(stream, invalidated) {
            Ok(terminal) => self.terminal = Some(terminal),
            Err(_error) => {
                self.style = OutputStyle::Plain;
                self.terminal = None;
            }
        }
        self
    }

    pub(super) fn can_render_activity(&mut self) -> bool {
        self.refresh_terminal();
        self.activity_dimensions().is_some()
    }

    pub(super) const fn visible_activity_rows(&self) -> usize {
        self.last_activity_rows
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
        self.last_activity_rows = 0;
        Ok(())
    }

    /// Renders one structured runtime event.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the underlying writer fails.
    pub fn render(&mut self, output: &InterpreterEvent) -> io::Result<()> {
        self.refresh_terminal();
        let durable = match output {
            InterpreterEvent::TurnStarted { turn: _, input: _ }
            | InterpreterEvent::ActionFinished(_)
            | InterpreterEvent::TurnFinished {
                turn: _,
                outcome: _,
                steps: _,
                elapsed_millis: _,
            } => return Ok(()),
            InterpreterEvent::Activity(activity) => return self.render_activity(*activity),
            InterpreterEvent::Subagents(_activity) => return Ok(()),
            InterpreterEvent::ActivityFinished(activity) => return self.finish_activity(*activity),
            InterpreterEvent::AssistantDelta(text) => DurableOutput::Delta(text),
            InterpreterEvent::AssistantText(text) => {
                DurableOutput::block(OutputKind::Assistant, LineKind::Assistant, text.clone())
            }
            InterpreterEvent::ShellCommand(command) => {
                let width = self
                    .command_columns()
                    .saturating_sub(self.indentation().len() + 2);
                let command = command_preview(command, width);
                DurableOutput::block(
                    OutputKind::ShellCommand,
                    LineKind::Tool,
                    shell_command_line(&command),
                )
            }
            InterpreterEvent::CommandResult(result) => DurableOutput::block(
                OutputKind::Action,
                LineKind::CommandOutput,
                result.rendered(),
            ),
            InterpreterEvent::FileEdited(path) => {
                DurableOutput::block(OutputKind::Action, LineKind::Tool, file_edited_line(path))
            }
            InterpreterEvent::ActionStarted(summary) => {
                DurableOutput::block(OutputKind::Action, LineKind::Tool, summary.started())
            }
            InterpreterEvent::Status(status) => {
                DurableOutput::block(OutputKind::Action, LineKind::Tool, status.clone())
            }
            InterpreterEvent::Inspection(inspection) => DurableOutput::block(
                OutputKind::Action,
                LineKind::Notice,
                render_inspection(inspection),
            ),
            InterpreterEvent::Notice(notice) => {
                DurableOutput::block(OutputKind::Action, LineKind::Notice, notice.clone())
            }
            InterpreterEvent::Error(error) => {
                DurableOutput::block(OutputKind::Action, LineKind::Error, error_line(error))
            }
        };
        let replaces_activity = self.clear_activity()?;
        match durable {
            DurableOutput::Delta(text) => {
                self.begin_output(OutputKind::Assistant, replaces_activity)?;
                self.render_delta(text)?;
            }
            DurableOutput::Block {
                output_kind,
                line_kind,
                text,
            } => {
                self.begin_output(output_kind, replaces_activity)?;
                self.finish_stream()?;
                self.render_block(&text, line_kind)?;
            }
        }
        self.writer.flush()
    }

    pub(super) fn render_transient_stack(&mut self, lines: &[String]) -> io::Result<()> {
        self.render_transient_stack_with_kind(lines, ActivityKind::Running)
    }

    /// Prints every command line without the activity preview's truncation.
    pub(super) fn render_expanded_command(&mut self, command: &str) -> io::Result<()> {
        self.clear_activity()?;
        self.finish_stream()?;
        let mut text = String::from("$ ");
        for character in command.chars() {
            if character == '\n' {
                text.push('\n');
            } else if character == '\t' {
                text.push_str("    ");
            } else if character.is_control() {
                text.extend(character.escape_default());
            } else {
                text.push(character);
            }
        }
        self.render_block(&text, LineKind::Tool)?;
        self.writer.flush()
    }

    pub(super) fn retain_activity_stack(&mut self, lines: &[String]) -> io::Result<()> {
        self.render_transient_stack(lines)?;
        if self.transient_rows != 0 {
            self.writer.write_all(b"\n")?;
            self.transient_rows = 0;
            self.output_kind = Some(OutputKind::Action);
        }
        self.last_activity_rows = 0;
        self.writer.flush()
    }

    /// Aligns a shell answer with tool results without changing ordinary REPL text.
    pub(super) fn render_shell_answer(&mut self, text: &str) -> io::Result<()> {
        self.refresh_terminal();
        let replaces_activity = self.clear_activity()?;
        self.begin_output(OutputKind::Assistant, replaces_activity)?;
        self.finish_stream()?;
        self.render_block(text, LineKind::ShellAnswer)?;
        self.writer.flush()
    }

    fn render_transient_stack_with_kind(
        &mut self,
        lines: &[String],
        kind: ActivityKind,
    ) -> io::Result<()> {
        self.refresh_terminal();
        if self.activity_dimensions().is_none() {
            self.clear_activity()?;
            return Ok(());
        }
        self.finish_stream()?;
        if self.transient_rows == 0 && !lines.is_empty() {
            self.begin_activity(kind)?;
        }
        let replacing = self.clear_activity()?;
        let Some((columns, rows)) = self.activity_dimensions() else {
            return self.writer.flush();
        };
        let lines = &lines[lines.len().saturating_sub(rows)..];
        if lines.is_empty() {
            return self.writer.flush();
        }
        self.start_fresh_line()?;
        let indentation = self.indentation();
        let width = columns.saturating_sub(indentation.len()).saturating_sub(1);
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
        self.last_activity_rows = lines.len();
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

    /// Separates a completed turn from the next shell prompt.
    pub(super) fn blank_line(&mut self) -> io::Result<()> {
        self.flush()?;
        self.writer.write_all(b"\n")?;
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
        match &self.terminal {
            Some(terminal) => match terminal.size {
                Some((columns, _rows)) => columns,
                None => DEFAULT_COMMAND_COLUMNS,
            },
            None => DEFAULT_COMMAND_COLUMNS,
        }
    }

    fn activity_dimensions(&self) -> Option<(usize, usize)> {
        if !self.style.uses_cursor_controls() {
            return None;
        }
        let (columns, rows) = match &self.terminal {
            Some(terminal) => terminal.size?,
            None => (DEFAULT_COMMAND_COLUMNS, usize::MAX),
        };
        if columns <= self.indentation().len() + 1 || rows <= 1 {
            return None;
        }
        Some((columns, rows - 1))
    }

    fn refresh_terminal(&mut self) {
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        if terminal.refresh() {
            self.transient_rows = 0;
            self.stream_open = false;
            self.stream_at_line_start = true;
            self.output_kind = None;
            self.fresh_line = true;
        }
    }

    fn begin_output(&mut self, output_kind: OutputKind, replaces_activity: bool) -> io::Result<()> {
        self.start_fresh_line()?;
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
        self.start_fresh_line()?;
        if !self.output_started {
            self.writer.write_all(b"\n")?;
            self.output_started = true;
            return Ok(());
        }
        match (kind, self.output_kind) {
            (ActivityKind::Thinking { attempt: _ }, Some(OutputKind::Action))
            | (ActivityKind::Thinking { attempt: _ }, Some(OutputKind::Assistant))
            | (ActivityKind::Thinking { attempt: _ }, Some(OutputKind::ShellCommand))
            | (ActivityKind::Running, Some(OutputKind::Assistant)) => {
                self.writer.write_all(b"\n")?;
            }
            (ActivityKind::Thinking { attempt: _ }, None)
            | (ActivityKind::Running, None)
            | (ActivityKind::Running, Some(OutputKind::Action))
            | (ActivityKind::Running, Some(OutputKind::ShellCommand)) => {}
        }
        Ok(())
    }

    fn render_activity(&mut self, activity: InterpreterActivity) -> io::Result<()> {
        self.draw_activity(activity)
    }

    fn finish_activity(&mut self, activity: InterpreterActivity) -> io::Result<()> {
        self.refresh_terminal();
        if !self.style.uses_cursor_controls() || self.transient_rows == 0 {
            return Ok(());
        }
        self.draw_activity(activity)
    }

    fn draw_activity(&mut self, activity: InterpreterActivity) -> io::Result<()> {
        self.render_transient_stack_with_kind(&[activity.rendered()], activity.kind)
    }

    fn clear_activity(&mut self) -> io::Result<bool> {
        self.refresh_terminal();
        if self.transient_rows == 0 {
            return Ok(false);
        }
        for row in 0..self.transient_rows {
            self.writer.write_all(b"\r\x1b[2K")?;
            if row + 1 != self.transient_rows {
                self.writer.write_all(b"\x1b[1A")?;
            }
        }
        self.transient_rows = 0;
        Ok(true)
    }

    fn start_fresh_line(&mut self) -> io::Result<()> {
        if self.fresh_line {
            self.writer.write_all(b"\r\n")?;
            self.fresh_line = false;
            self.output_started = true;
        }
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
            LineKind::CommandOutput | LineKind::ShellAnswer => format!("{indentation}  "),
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
            (
                OutputStyle::Ansi | OutputStyle::Monochrome,
                LineKind::Tool | LineKind::CommandOutput,
            ) => Some("\x1b[2m"),
            (OutputStyle::Ansi, LineKind::Notice) => Some("\x1b[36m"),
            (OutputStyle::Ansi, LineKind::Error) => Some("\x1b[31m"),
            (OutputStyle::Ansi, LineKind::Assistant)
            | (OutputStyle::Ansi, LineKind::ShellAnswer)
            | (OutputStyle::Monochrome, LineKind::Assistant)
            | (OutputStyle::Monochrome, LineKind::ShellAnswer)
            | (OutputStyle::Monochrome, LineKind::Notice)
            | (OutputStyle::Monochrome, LineKind::Error)
            | (OutputStyle::Plain, LineKind::Assistant)
            | (OutputStyle::Plain, LineKind::ShellAnswer)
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

/// Splits one event into its stream fragment or its finished block.
enum DurableOutput<'a> {
    Delta(&'a str),
    Block {
        output_kind: OutputKind,
        line_kind: LineKind,
        text: String,
    },
}

impl DurableOutput<'_> {
    const fn block(output_kind: OutputKind, line_kind: LineKind, text: String) -> Self {
        Self::Block {
            output_kind,
            line_kind,
            text,
        }
    }
}

#[derive(Clone, Copy)]
enum LineKind {
    Assistant,
    ShellAnswer,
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

pub(super) fn format_duration(duration_millis: u64) -> String {
    if duration_millis < 1_000 {
        return format!("{duration_millis}ms");
    }
    let seconds = duration_millis.saturating_add(500) / 1_000;
    format!("{seconds}s")
}

fn command_preview(command: &str, width: usize) -> String {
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
    use std::ffi::OsStr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use nix::pty::{Winsize, openpty};
    use unicode_width::UnicodeWidthStr as _;

    use super::{InterpreterEvent, OutputStyle, ReplRenderer, command_preview};

    #[test]
    fn intermediate_text_has_a_blank_line_before_activity() {
        for style in [OutputStyle::Ansi, OutputStyle::Monochrome] {
            for text in ["I will inspect this.", "I will inspect this.\n"] {
                let mut renderer = ReplRenderer::new(Vec::new(), 1, style);
                renderer
                    .render(&InterpreterEvent::AssistantDelta(text.into()))
                    .unwrap();
                renderer
                    .render_transient_stack(&["◌ thinking".into()])
                    .unwrap();
                renderer
                    .render_transient_stack(&["◌ running · $ ls".into()])
                    .unwrap();
                let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
                assert!(
                    output.contains("I will inspect this.\n\n\r\x1b[2K"),
                    "{output:?}"
                );
                assert!(!output.contains("\n\n\n"), "{output:?}");
            }
        }
    }

    #[test]
    fn terminal_style_separates_color_from_cursor_controls() {
        for (terminal, term, no_color, expected) in [
            (true, Some("xterm-256color"), None, OutputStyle::Ansi),
            (true, None, None, OutputStyle::Ansi),
            (true, Some("xterm"), Some(""), OutputStyle::Ansi),
            (true, Some("xterm"), Some("1"), OutputStyle::Monochrome),
            (true, Some("xterm"), Some("0"), OutputStyle::Monochrome),
            (true, Some("dumb"), None, OutputStyle::Plain),
            (true, Some("dumb"), Some("1"), OutputStyle::Plain),
            (false, Some("xterm"), None, OutputStyle::Plain),
            (false, Some("xterm"), Some("1"), OutputStyle::Plain),
        ] {
            let style =
                OutputStyle::for_terminal(terminal, term.map(OsStr::new), no_color.map(OsStr::new));
            assert_eq!(style, expected, "{terminal} {term:?} {no_color:?}");
        }
    }

    #[test]
    fn monochrome_redraws_activity_without_coloring_notices_or_errors() {
        let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Monochrome);
        renderer
            .render_transient_stack(&[String::from("✓ ran · $ true"), String::from("◌ thinking")])
            .unwrap();
        renderer
            .render(&InterpreterEvent::Notice(String::from("notice")))
            .unwrap();
        renderer
            .render(&InterpreterEvent::Error(String::from("failure")))
            .unwrap();
        let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
        assert!(output.contains("\x1b[1A"), "{output:?}");
        assert!(output.contains("\x1b[2m"), "{output:?}");
        assert!(!output.contains("\x1b[36m"), "{output:?}");
        assert!(!output.contains("\x1b[31m"), "{output:?}");
        assert!(output.contains("notice"));
        assert!(output.contains("failure"));
    }

    #[test]
    fn terminal_resize_abandons_old_rows_before_drawing_at_the_new_width() {
        let terminal = openpty(
            Some(&Winsize {
                ws_row: 24,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .unwrap();
        let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
            .with_terminal(&terminal.slave, Arc::new(AtomicBool::new(false)));
        renderer
            .render(&InterpreterEvent::Notice(String::from(
                "PRECEDING SHELL TEXT",
            )))
            .unwrap();
        renderer
            .render_transient_stack(&[
                String::from("✓ ran · $ printf '界界界界界界界界界界界界界界'"),
                String::from("◌ thinking"),
            ])
            .unwrap();
        let offset = renderer.writer.len();
        rustix::termios::tcsetwinsize(
            &terminal.slave,
            rustix::termios::Winsize {
                ws_row: 24,
                ws_col: 20,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        renderer
            .render_transient_stack(&[
                String::from("✓ ran · $ printf '界界界界界界界界界界界界界界'"),
                String::from("◌ thinking"),
            ])
            .unwrap();
        let redraw = String::from_utf8(renderer.writer[offset..].to_vec()).unwrap();
        assert!(redraw.starts_with("\r\n"), "{redraw:?}");
        assert!(!redraw.contains("\x1b[1A"), "{redraw:?}");
        assert_eq!(renderer.command_columns(), 20);
        for line in redraw.lines() {
            let line = line
                .replace("\x1b[2K", "")
                .replace("\x1b[2m", "")
                .replace("\x1b[0m", "");
            assert!(line.width() < 20, "{line:?}");
        }
        let offset = renderer.writer.len();
        renderer
            .render_transient_stack(&[String::from("✓ ran · $ true")])
            .unwrap();
        assert!(String::from_utf8_lossy(&renderer.writer[offset..]).contains("\x1b[1A"));
    }

    #[test]
    fn invalidated_terminal_region_is_not_erased_by_flush_or_retention() {
        for retain in [false, true] {
            let terminal = openpty(
                Some(&Winsize {
                    ws_row: 24,
                    ws_col: 80,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                }),
                None,
            )
            .unwrap();
            let invalidated = Arc::new(AtomicBool::new(false));
            let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
                .with_terminal(&terminal.slave, Arc::clone(&invalidated));
            renderer
                .render_transient_stack(&[
                    String::from("✓ ran · $ true"),
                    String::from("◌ thinking"),
                ])
                .unwrap();
            renderer.writer.extend_from_slice(b"\r\nHUMAN PROMPT");
            invalidated.store(true, Ordering::SeqCst);
            let offset = renderer.writer.len();
            if retain {
                renderer
                    .retain_activity_stack(&[String::from("✓ ran · $ true")])
                    .unwrap();
            } else {
                renderer.flush().unwrap();
            }
            let redraw = String::from_utf8(renderer.writer[offset..].to_vec()).unwrap();
            assert!(!redraw.contains("\x1b[1A"), "{redraw:?}");
            assert!(
                redraw.is_empty() || redraw.starts_with("\r\n"),
                "{redraw:?}"
            );
            assert!(!invalidated.load(Ordering::SeqCst));
            renderer.render_shell_answer("Done.").unwrap();
            assert_eq!(renderer.transient_rows, 0);
        }
    }

    #[test]
    fn unknown_and_tiny_terminal_sizes_never_paint_an_erasable_stack() {
        for (columns, rows) in [(0, 0), (2, 24), (80, 1)] {
            let terminal = openpty(
                Some(&Winsize {
                    ws_row: rows,
                    ws_col: columns,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                }),
                None,
            )
            .unwrap();
            let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
                .with_terminal(&terminal.slave, Arc::new(AtomicBool::new(false)));
            renderer
                .render_transient_stack(&[String::from("◌ thinking")])
                .unwrap();
            assert_eq!(renderer.transient_rows, 0, "{columns}x{rows}");
            assert!(renderer.into_inner().unwrap().is_empty());
        }
        let file = tempfile::tempfile().unwrap();
        let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
            .with_terminal(&file, Arc::new(AtomicBool::new(false)));
        renderer
            .render_transient_stack(&[String::from("◌ thinking")])
            .unwrap();
        assert!(renderer.into_inner().unwrap().is_empty());
    }

    #[test]
    fn terminal_height_caps_the_painted_region_before_it_scrolls_out_of_view() {
        let terminal = openpty(
            Some(&Winsize {
                ws_row: 3,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .unwrap();
        let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
            .with_terminal(&terminal.slave, Arc::new(AtomicBool::new(false)));
        renderer
            .render_transient_stack(&[
                String::from("✓ ran · $ one"),
                String::from("✓ ran · $ two"),
                String::from("✓ ran · $ three"),
                String::from("◌ thinking"),
            ])
            .unwrap();
        assert_eq!(renderer.transient_rows, 2);
        let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
        assert!(!output.contains("$ one"));
        assert!(!output.contains("$ two"));
        assert!(output.contains("$ three"));
        assert!(output.contains("thinking"));
    }

    #[test]
    fn terminal_descriptor_and_signal_registrations_follow_renderer_lifetime() {
        let terminal = openpty(
            Some(&Winsize {
                ws_row: 24,
                ws_col: 47,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .unwrap();
        let invalidated = Arc::new(AtomicBool::new(false));
        let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
            .with_terminal(&terminal.slave, Arc::clone(&invalidated));
        drop(terminal.slave);
        renderer
            .render_transient_stack(&[String::from("◌ thinking")])
            .unwrap();
        assert_eq!(renderer.command_columns(), 47);
        assert!(Arc::strong_count(&invalidated) > 1);
        drop(renderer);
        assert_eq!(Arc::strong_count(&invalidated), 1);
    }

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
            .render(&InterpreterEvent::AssistantDelta(String::from("Done.")))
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
            .render(&InterpreterEvent::AssistantDelta(String::from("Done.")))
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
