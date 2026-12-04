//! Renders structured runtime output beneath a numbered prompt.

mod markdown;

use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use ansi_interpreter::{ActivityKind, InterpreterActivity, InterpreterEvent};

use super::inspection::{error_line, file_edited_line, render_inspection, shell_command_line};
use markdown::{MarkdownStreamer, is_diff_notice, style_diff_line};

const DEFAULT_COMMAND_COLUMNS: usize = 120;

fn render_activity(activity: InterpreterActivity) -> String {
    let label = match activity.kind {
        ActivityKind::Thinking { attempt: 1 } => String::from("thinking"),
        ActivityKind::Thinking { attempt } => format!("thinking · attempt {attempt}"),
        ActivityKind::Running => String::from("running"),
    };
    if activity.elapsed_millis < 1_000 {
        return format!("◌ {label}…");
    }
    format!("◌ {label} · {}s", activity.elapsed_millis / 1_000)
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
    /// use ansi_ui::OutputStyle;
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
    markdown: MarkdownStreamer,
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
    /// use ansi_interpreter::InterpreterEvent;
    /// use ansi_ui::{OutputStyle, ReplRenderer};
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
            markdown: MarkdownStreamer::new(),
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
        self.markdown.reset();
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
            | InterpreterEvent::ReasoningDelta(_)
            | InterpreterEvent::TurnFinished {
                turn: _,
                outcome: _,
                steps: _,
                elapsed_millis: _,
            } => return Ok(()),
            InterpreterEvent::Activity(activity) => return self.render_activity(*activity),
            InterpreterEvent::Subagents(_activity) => return Ok(()),
            InterpreterEvent::TurnUsage(_usage) => return Ok(()),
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
                let kind = if is_diff_notice(notice) {
                    LineKind::DiffNotice
                } else {
                    LineKind::Notice
                };
                DurableOutput::block(OutputKind::Action, kind, notice.clone())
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
            self.markdown.reset();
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
        self.render_transient_stack_with_kind(&[render_activity(activity)], activity.kind)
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
        let style = self.style;
        let writer = &mut self.writer;
        self.markdown
            .push_delta(text, style, &indentation, |chunk| {
                writer.write_all(chunk.as_bytes())
            })?;
        self.writer.flush()
    }

    fn finish_stream(&mut self) -> io::Result<()> {
        if self.stream_open {
            let indentation = self.indentation();
            let style = self.style;
            let writer = &mut self.writer;
            let need_newline = self.markdown.finish(style, &indentation, |chunk| {
                writer.write_all(chunk.as_bytes())
            })?;
            if need_newline {
                self.writer.write_all(b"\n")?;
            }
        }
        self.stream_open = false;
        Ok(())
    }

    fn render_block(&mut self, text: &str, kind: LineKind) -> io::Result<()> {
        let indentation = self.indentation();
        let indentation = match kind {
            LineKind::CommandOutput | LineKind::ShellAnswer => format!("{indentation}  "),
            LineKind::Assistant
            | LineKind::Tool
            | LineKind::Notice
            | LineKind::DiffNotice
            | LineKind::Error => indentation,
        };

        if matches!(kind, LineKind::Assistant | LineKind::ShellAnswer) {
            for line in MarkdownStreamer::render_block(text, self.style) {
                writeln!(self.writer, "{indentation}{line}")?;
            }
            return Ok(());
        }

        if matches!(kind, LineKind::DiffNotice) {
            if text.is_empty() {
                return self.render_line(&indentation, "", LineKind::Notice);
            }
            for line in text.split_inclusive('\n') {
                let line = line.strip_suffix('\n').unwrap_or(line);
                if let Some(styled) = style_diff_line(line, self.style) {
                    writeln!(self.writer, "{indentation}{styled}")?;
                } else {
                    writeln!(self.writer, "{indentation}{line}")?;
                }
            }
            return Ok(());
        }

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
            | (OutputStyle::Ansi, LineKind::DiffNotice)
            | (OutputStyle::Monochrome, LineKind::Assistant)
            | (OutputStyle::Monochrome, LineKind::ShellAnswer)
            | (OutputStyle::Monochrome, LineKind::Notice)
            | (OutputStyle::Monochrome, LineKind::DiffNotice)
            | (OutputStyle::Monochrome, LineKind::Error)
            | (OutputStyle::Plain, LineKind::Assistant)
            | (OutputStyle::Plain, LineKind::ShellAnswer)
            | (OutputStyle::Plain, LineKind::Tool)
            | (OutputStyle::Plain, LineKind::CommandOutput)
            | (OutputStyle::Plain, LineKind::Notice)
            | (OutputStyle::Plain, LineKind::DiffNotice)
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
    DiffNotice,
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
mod tests;
