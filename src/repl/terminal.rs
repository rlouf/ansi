//! Integrates the host-facing REPL events with reedline.

use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};

use reedline::{Prompt, PromptEditMode, PromptHistorySearch, Reedline, Signal};

use super::{InterruptContext, ReplEvent, ReplSession, interrupt_event, parse_event};

/// Reads edited terminal input without owning any runtime behavior.
pub struct TerminalRepl {
    editor: Reedline,
    displayed_header: Option<String>,
}

impl TerminalRepl {
    /// Creates a reedline editor with history and bracketed paste enabled.
    ///
    /// ANSI prompt styling is automatically disabled when standard output is
    /// not a terminal.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ansi::repl::TerminalRepl;
    ///
    /// let mut repl = TerminalRepl::new();
    /// let _ = &mut repl;
    /// ```
    #[must_use]
    pub fn new() -> Self {
        let ansi = io::stdout().is_terminal();
        let editor = Reedline::create()
            .use_bracketed_paste(true)
            .with_ansi_colors(ansi);
        Self {
            editor,
            displayed_header: None,
        }
    }

    /// Reads one host-facing event at the current session prompt.
    ///
    /// A successful text or shell submission receives the session's next turn
    /// number. Magic commands receive no turn. Ctrl-C reports
    /// [`ReplEvent::InputCancelled`], and Ctrl-D on the empty reedline buffer
    /// reports [`ReplEvent::QuitRequested`].
    ///
    /// # Errors
    ///
    /// Returns an I/O error if reedline cannot read the terminal or write the
    /// session header.
    pub fn read_event(&mut self, session: &ReplSession) -> io::Result<ReplEvent> {
        self.display_header(session)?;
        let prompt = TurnPrompt::new(session.next_turn());
        loop {
            let signal = self.editor.read_line(&prompt)?;
            if let Signal::Success(input) = &signal {
                return match parse_event(input, session.next_turn()) {
                    Ok(Some(event)) => Ok(event),
                    Ok(None) => continue,
                    Err(error) => Ok(ReplEvent::ParseError(error)),
                };
            }
            return decode_signal(signal, session.next_turn());
        }
    }

    fn display_header(&mut self, session: &ReplSession) -> io::Result<()> {
        let header = session.display_header();
        if self.displayed_header.as_deref() == Some(&header) {
            return Ok(());
        }
        let mut output = io::stdout().lock();
        writeln!(output, "{header}")?;
        output.flush()?;
        self.displayed_header = Some(header);
        Ok(())
    }
}

impl Default for TerminalRepl {
    fn default() -> Self {
        Self::new()
    }
}

fn decode_signal(signal: Signal, next_turn: u64) -> io::Result<ReplEvent> {
    if let Signal::Success(input) = &signal {
        return match parse_event(input, next_turn) {
            Ok(Some(event)) => Ok(event),
            Ok(None) => Ok(ReplEvent::InputCancelled),
            Err(error) => Ok(ReplEvent::ParseError(error)),
        };
    }
    if let Signal::CtrlC = signal {
        return Ok(interrupt_event(InterruptContext::Editing));
    }
    if let Signal::CtrlD = signal {
        return Ok(ReplEvent::QuitRequested);
    }
    if let Signal::HostCommand(command) = &signal {
        return match parse_event(command, next_turn) {
            Ok(Some(event)) => Ok(event),
            Ok(None) => Ok(ReplEvent::InputCancelled),
            Err(error) => Ok(ReplEvent::ParseError(error)),
        };
    }
    if let Signal::ExternalBreak(_buffer) = signal {
        return Ok(ReplEvent::CancelRequested);
    }
    Err(io::Error::other("reedline returned an unsupported signal"))
}

struct TurnPrompt {
    turn: String,
    indentation: String,
}

impl TurnPrompt {
    fn new(turn: u64) -> Self {
        let turn = turn.to_string();
        let indentation = " ".repeat(turn.len() + 3);
        Self { turn, indentation }
    }
}

impl Prompt for TurnPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.turn)
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed(" › ")
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.indentation)
    }

    fn render_prompt_history_search_indicator(
        &self,
        history_search: PromptHistorySearch,
    ) -> Cow<'_, str> {
        Cow::Owned(format!("(reverse-search: {}) ", history_search.term))
    }
}

#[cfg(test)]
mod tests {
    use reedline::Signal;

    use super::decode_signal;
    use crate::repl::ReplEvent;

    #[test]
    fn ctrl_c_cancels_editing_without_quitting() {
        assert_eq!(
            decode_signal(Signal::CtrlC, 12).unwrap(),
            ReplEvent::InputCancelled
        );
    }

    #[test]
    fn ctrl_d_requests_quit_without_terminating() {
        assert_eq!(
            decode_signal(Signal::CtrlD, 12).unwrap(),
            ReplEvent::QuitRequested
        );
    }
}
