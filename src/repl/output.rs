//! Renders structured runtime output beneath a numbered prompt.

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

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
    output_kind: Option<OutputKind>,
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
            output_kind: None,
        }
    }

    /// Updates the turn used to calculate hanging indentation.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a pending streamed message cannot be finished.
    pub fn set_turn(&mut self, turn: u64) -> io::Result<()> {
        self.finish_stream()?;
        self.turn = turn;
        self.output_kind = None;
        Ok(())
    }

    /// Renders one structured runtime event.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the underlying writer fails.
    pub fn render(&mut self, output: &ReplOutput) -> io::Result<()> {
        let output_kind = match output {
            ReplOutput::AssistantText(_) | ReplOutput::AssistantDelta(_) => OutputKind::Assistant,
            ReplOutput::ShellCommand(_)
            | ReplOutput::CommandOutput(_)
            | ReplOutput::FileEdited(_)
            | ReplOutput::Status(_)
            | ReplOutput::Notice(_)
            | ReplOutput::Error(_) => OutputKind::Action,
        };
        self.begin_output(output_kind)?;
        match output {
            ReplOutput::AssistantDelta(text) => self.render_delta(text),
            ReplOutput::AssistantText(text) => {
                self.finish_stream()?;
                self.render_block(text, LineKind::Assistant)
            }
            ReplOutput::ShellCommand(command) => {
                self.finish_stream()?;
                self.render_block(&format!("$ {command}"), LineKind::Tool)
            }
            ReplOutput::CommandOutput(output) => {
                self.finish_stream()?;
                self.render_block(output, LineKind::CommandOutput)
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
        }?;
        self.writer.flush()
    }

    /// Finishes any streamed line and flushes the writer.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the underlying writer fails.
    pub fn flush(&mut self) -> io::Result<()> {
        self.finish_stream()?;
        self.writer.flush()
    }

    /// Finishes pending streamed text and returns the underlying writer.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the pending streamed line cannot be finished.
    pub fn into_inner(mut self) -> io::Result<W> {
        self.finish_stream()?;
        Ok(self.writer)
    }

    fn indentation(&self) -> String {
        " ".repeat(self.turn.to_string().len() + 1)
    }

    fn begin_output(&mut self, output_kind: OutputKind) -> io::Result<()> {
        match self.output_kind {
            None => self.writer.write_all(b"\n")?,
            Some(OutputKind::Action) if output_kind == OutputKind::Assistant => {
                self.writer.write_all(b"\n")?;
            }
            Some(OutputKind::Action) | Some(OutputKind::Assistant) => {}
        }
        self.output_kind = Some(output_kind);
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
}
