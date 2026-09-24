//! Integrates the host-facing REPL events with reedline.

use std::borrow::Cow;
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::Command;

use nu_ansi_term::Color as AnsiColor;
use reedline::{
    Color, DefaultCompleter, FileBackedHistory, Prompt, PromptEditMode, PromptHistorySearch,
    Reedline, Signal,
};

use super::{
    InterruptContext, ReplEvent, ReplInput, ReplSession, ReplSubmission, interrupt_event,
    magic_command_completions, parse_event,
};

/// Reads execution shortcuts and preserves edits for the next prompt.
pub(crate) struct ExecutionInput<'a> {
    editor: &'a mut Option<Reedline>,
    settings: Option<rustix::termios::Termios>,
}

impl ExecutionInput<'_> {
    /// Collects pending input and reports a request to reveal the command.
    pub(crate) fn poll(&mut self) -> io::Result<bool> {
        use crossterm::event::{self, Event, KeyCode, KeyEventKind};
        use reedline::{EditCommand, EditMode, Emacs, ReedlineEvent, ReedlineRawEvent};

        let Some(editor) = self.editor.as_mut() else {
            return Ok(false);
        };
        let mut expand = false;
        while event::poll(std::time::Duration::ZERO)? {
            let event = event::read()?;
            if let Event::Key(key) = &event {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                if key.code == KeyCode::Tab {
                    expand = true;
                    continue;
                }
                if key.code == KeyCode::Enter {
                    editor.run_edit_commands(&[EditCommand::InsertNewline]);
                    continue;
                }
            }
            let Ok(event) = ReedlineRawEvent::try_from(event) else {
                continue;
            };
            if let ReedlineEvent::Edit(commands) = Emacs::default().parse_event(event) {
                editor.run_edit_commands(&commands);
            }
        }
        Ok(expand)
    }
}

impl Drop for ExecutionInput<'_> {
    fn drop(&mut self) {
        if let Some(settings) = &self.settings {
            let _result = rustix::termios::tcsetattr(
                io::stdin(),
                rustix::termios::OptionalActions::Now,
                settings,
            );
        }
    }
}

/// Reads edited terminal input without owning any runtime behavior.
pub struct TerminalRepl {
    editor: Option<Reedline>,
    ansi: bool,
    displayed_header: Option<String>,
    prompt_displayed: bool,
    piped_consumed: bool,
    editor_file: Option<PathBuf>,
    observer: Option<Observation>,
    observed_turn: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

pub(crate) trait BackgroundObserver: Send {
    fn poll(&mut self) -> (Vec<String>, u64);
    fn acknowledge(&mut self);
}

/// Hands an observation to the editor a line at a time, acknowledging it
/// once every line is accepted.
///
/// reedline 0.49 prints the external lines it has collected, counts one row
/// for each, and then checks that count against the cursor position it asks
/// the terminal for. It asks before flushing the lines it queued, so the
/// terminal answers with the row they started on. Two or more lines in one
/// batch look like drift, and reedline re-anchors its prompt at the top of
/// the screen with a screenful of newlines, which pushes the transcript into
/// scrollback. A batch of one line passes the check, so `send` is given one
/// line at a time and should accept it only once the editor has taken the
/// previous one.
fn publish_observation(
    observer: &mut dyn BackgroundObserver,
    mut send: impl FnMut(String) -> bool,
) -> Option<u64> {
    let (lines, next) = observer.poll();
    for line in lines.iter().flat_map(|line| line.split('\n')) {
        if !send(line.to_owned()) {
            return None;
        }
    }
    observer.acknowledge();
    Some(next)
}

/// How often the editor collects external lines while observing: it takes
/// one line per collection, so this bounds how fast a transcript streams.
const OBSERVED_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);

/// Sends a line once the editor has taken every earlier one (`pending` is
/// false), so it prints in a batch of its own. Gives up, sending nothing,
/// when `stop` is set first.
fn send_alone(
    pending: impl Fn() -> bool,
    stop: &std::sync::atomic::AtomicBool,
    send: impl FnOnce() -> bool,
) -> bool {
    while pending() {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    send()
}

impl TerminalRepl {
    /// Reads individual keys during execution while retaining terminal signals.
    pub(crate) fn execution_input(&mut self) -> io::Result<ExecutionInput<'_>> {
        use rustix::termios::{
            LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr,
        };

        let settings = if self.editor.is_some() {
            let settings = tcgetattr(io::stdin())?;
            let mut input = settings.clone();
            input
                .local_modes
                .remove(LocalModes::ICANON | LocalModes::ECHO);
            input.special_codes[SpecialCodeIndex::VMIN] = 1;
            input.special_codes[SpecialCodeIndex::VTIME] = 0;
            tcsetattr(io::stdin(), OptionalActions::Now, &input)?;
            Some(settings)
        } else {
            None
        };
        Ok(ExecutionInput {
            editor: &mut self.editor,
            settings,
        })
    }

    /// Creates a reedline editor with persistent history and bracketed paste.
    ///
    /// ANSI prompt styling is automatically disabled when standard output is
    /// not a terminal. Ctrl-O delegates the current buffer to `$VISUAL` or
    /// `$EDITOR` when either variable is configured.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ansi::ui::line::TerminalRepl;
    ///
    /// let mut repl = TerminalRepl::new();
    /// let _ = &mut repl;
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self::with_skill_names(&[])
    }

    /// Creates an editor that also completes selected `$skill-name` mentions.
    #[must_use]
    pub fn with_skill_names(skill_names: &[String]) -> Self {
        let ansi = super::OutputStyle::detect(&io::stdout()) == super::OutputStyle::Ansi;
        let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
        let (editor, editor_file) = if interactive {
            let mut commands = magic_command_completions();
            for name in skill_names {
                commands.push("$".to_owned() + name);
            }
            let mut editor = Reedline::create()
                .use_bracketed_paste(true)
                .with_ansi_colors(ansi)
                .with_completer(Box::new(DefaultCompleter::new_with_wordlen(commands, 1)));
            if let Some(history) = persistent_history() {
                editor = editor.with_history(Box::new(history));
            }
            let editor_file = external_editor();
            if let Some((command, path)) = &editor_file {
                editor = editor.with_buffer_editor(clone_command(command), path.clone());
            }
            (Some(editor), editor_file.map(|(_command, path)| path))
        } else {
            (None, None)
        };
        Self {
            editor,
            ansi,
            displayed_header: None,
            prompt_displayed: false,
            piped_consumed: false,
            editor_file,
            observer: None,
            observed_turn: std::sync::Arc::default(),
        }
    }

    pub(crate) fn observe(&mut self, mut observer: Box<dyn BackgroundObserver>) {
        if let Some(editor) = self.editor.take() {
            let printer = reedline::ExternalPrinter::default();
            let sender = printer.sender();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stopping = std::sync::Arc::clone(&stop);
            let turn = std::sync::Arc::clone(&self.observed_turn);
            let thread = std::thread::spawn(move || {
                while !stopping.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Some(next) = publish_observation(observer.as_mut(), |line| {
                        send_alone(
                            || !sender.is_empty(),
                            &stopping,
                            || sender.try_send(line).is_ok(),
                        )
                    }) {
                        turn.store(next, std::sync::atomic::Ordering::Relaxed);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            });
            self.observer = Some(Observation {
                stop,
                thread: Some(thread),
            });
            self.editor = Some(
                editor
                    .with_external_printer(printer)
                    .with_poll_interval(OBSERVED_POLL_INTERVAL),
            );
        }
    }

    /// Reads one host-facing event at the current session prompt.
    ///
    /// A successful text or shell submission receives the session's next turn
    /// number. Redirected stdin is consumed in full as one submission. Magic
    /// commands receive no turn. Ctrl-C reports
    /// [`ReplEvent::InputCancelled`], and Ctrl-D on the empty reedline buffer
    /// reports [`ReplEvent::QuitRequested`].
    ///
    /// # Errors
    ///
    /// Returns an I/O error if reedline cannot read the terminal or write the
    /// session header.
    pub fn read_event(&mut self, session: &ReplSession) -> io::Result<ReplEvent> {
        if self.editor.is_none() {
            if self.piped_consumed {
                return Ok(ReplEvent::QuitRequested);
            }
            let mut input = String::new();
            io::stdin().read_to_string(&mut input)?;
            self.piped_consumed = true;
            if input.is_empty() {
                return Ok(ReplEvent::QuitRequested);
            }
            return Ok(ReplEvent::Submitted(ReplSubmission::new(
                ReplInput::Text(input),
                session.next_turn(),
            )));
        }
        let header_displayed = self.display_header(session)?;
        if self.prompt_displayed && !header_displayed {
            let mut output = io::stdout().lock();
            writeln!(output)?;
            output.flush()?;
        }
        self.prompt_displayed = true;
        let Some(editor) = self.editor.as_mut() else {
            return Err(io::Error::other("interactive editor disappeared"));
        };
        let mut prompt = TurnPrompt::new(session.next_turn());
        if self.observer.is_some() {
            self.observed_turn
                .store(session.next_turn(), std::sync::atomic::Ordering::Relaxed);
            prompt.live = Some(std::sync::Arc::clone(&self.observed_turn));
        }
        loop {
            let signal = editor.read_line(&prompt)?;
            if let Signal::Success(input) = &signal {
                return match parse_event(input, prompt.number()) {
                    Ok(Some(event)) => Ok(event),
                    Ok(None) => continue,
                    Err(error) => Ok(ReplEvent::ParseError(error)),
                };
            }
            return decode_signal(signal, prompt.number());
        }
    }

    pub(crate) fn display_submission(
        &mut self,
        session: &ReplSession,
        input: &str,
    ) -> io::Result<()> {
        self.display_header(session)?;
        let rail = format!("{} │", session.next_turn());
        if self.ansi {
            println!("{} {input}", AnsiColor::LightCyan.paint(rail));
        } else {
            println!("{rail} {input}");
        }
        self.prompt_displayed = true;
        Ok(())
    }

    fn display_header(&mut self, session: &ReplSession) -> io::Result<bool> {
        let header = session.display_header();
        if self.displayed_header.as_deref() == Some(&header) {
            return Ok(false);
        }
        let mut output = io::stdout().lock();
        if self.ansi {
            writeln!(output, "\x1b[2m{header}\x1b[0m")?;
        } else {
            writeln!(output, "{header}")?;
        }
        writeln!(output)?;
        output.flush()?;
        self.displayed_header = Some(header);
        Ok(true)
    }
}

struct Observation {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Observation {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

impl Drop for TerminalRepl {
    fn drop(&mut self) {
        if let Some(path) = &self.editor_file {
            let _result = fs::remove_file(path);
        }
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

fn persistent_history() -> Option<FileBackedHistory> {
    let path = if let Some(state) = env::var_os("XDG_STATE_HOME") {
        PathBuf::from(state).join("ansi/history")
    } else {
        let home = env::var_os("HOME")?;
        PathBuf::from(home).join(".local/state/ansi/history")
    };
    let parent = path.parent()?;
    fs::create_dir_all(parent).ok()?;
    FileBackedHistory::with_file(1_000, path).ok()
}

fn external_editor() -> Option<(Command, PathBuf)> {
    let editor = env::var("VISUAL")
        .ok()
        .or_else(|| env::var("EDITOR").ok())?;
    let editor = shell_words::split(&editor).ok()?;
    let (program, arguments) = editor.split_first()?;
    let mut command = Command::new(program);
    command.args(arguments);
    let file = tempfile::Builder::new()
        .prefix("ansi-editor-")
        .suffix(".md")
        .tempfile()
        .ok()?;
    let (_file, path) = file.keep().ok()?;
    Some((command, path))
}

fn clone_command(command: &Command) -> Command {
    let mut clone = Command::new(command.get_program());
    clone.args(command.get_args());
    clone
}

struct TurnPrompt {
    turn: String,
    indentation: String,
    live: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
}

impl TurnPrompt {
    fn new(turn: u64) -> Self {
        let turn = turn.to_string();
        let indentation = format!("{}│ ", " ".repeat(turn.len() + 1));
        Self {
            turn,
            indentation,
            live: None,
        }
    }
}

impl TurnPrompt {
    fn number(&self) -> u64 {
        match &self.live {
            Some(turn) => turn.load(std::sync::atomic::Ordering::Relaxed),
            None => self.turn.parse().unwrap_or(1),
        }
    }
}

impl Prompt for TurnPrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Owned(self.number().to_string())
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed(" │ ")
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

    fn get_prompt_color(&self) -> Color {
        Color::Cyan
    }

    fn get_indicator_color(&self) -> Color {
        Color::Cyan
    }

    fn get_prompt_multiline_color(&self) -> AnsiColor {
        AnsiColor::LightCyan
    }
}

#[cfg(test)]
mod tests {
    use reedline::{Prompt, PromptEditMode, Signal};

    use super::{AnsiColor, TurnPrompt, decode_signal};
    use crate::ui::line::ReplEvent;

    #[test]
    fn turn_prompt_uses_a_continuous_multiline_rail() {
        let prompt = TurnPrompt::new(12);
        assert_eq!(prompt.render_prompt_left().as_ref(), "12");
        assert_eq!(
            prompt
                .render_prompt_indicator(PromptEditMode::Default)
                .as_ref(),
            " │ "
        );
        assert_eq!(prompt.render_prompt_multiline_indicator().as_ref(), "   │ ");
        assert_eq!(prompt.get_prompt_color(), reedline::Color::Cyan);
        assert_eq!(prompt.get_indicator_color(), reedline::Color::Cyan);
        assert_eq!(prompt.get_prompt_multiline_color(), AnsiColor::LightCyan);
    }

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

#[cfg(test)]
mod observation_tests {
    use super::*;

    #[test]
    fn full_display_queue_does_not_acknowledge_or_advance_prompt() {
        struct Observer {
            accepted: usize,
        }
        impl BackgroundObserver for Observer {
            fn poll(&mut self) -> (Vec<String>, u64) {
                (vec!["hello".into()], 7)
            }
            fn acknowledge(&mut self) {
                self.accepted += 1;
            }
        }
        let printer = reedline::ExternalPrinter::default();
        let sender = printer.sender();
        while sender.try_send("occupied".into()).is_ok() {}
        let mut observer = Observer { accepted: 0 };
        assert_eq!(
            publish_observation(&mut observer, |message| sender.try_send(message).is_ok()),
            None
        );
        assert_eq!(observer.accepted, 0);
        let receiver = printer.receiver();
        while receiver.try_recv().is_ok() {}
        assert_eq!(
            publish_observation(&mut observer, |message| sender.try_send(message).is_ok()),
            Some(7)
        );
        assert_eq!(observer.accepted, 1);
        assert_eq!(receiver.try_recv().unwrap(), "hello");
    }

    #[test]
    fn an_observation_reaches_the_editor_one_line_at_a_time() {
        struct Observer;
        impl BackgroundObserver for Observer {
            fn poll(&mut self) -> (Vec<String>, u64) {
                (
                    vec!["  $ true".into(), "    succeeded\n    exit 0".into()],
                    3,
                )
            }
            fn acknowledge(&mut self) {}
        }
        let mut sent = Vec::new();
        assert_eq!(
            publish_observation(&mut Observer, |line| {
                sent.push(line);
                true
            }),
            Some(3)
        );
        assert_eq!(sent, ["  $ true", "    succeeded", "    exit 0"]);
    }

    #[test]
    fn a_line_waits_for_the_editor_to_take_the_last_one() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let stop = AtomicBool::new(false);
        let checks = AtomicUsize::new(0);
        let pending = || checks.fetch_add(1, Ordering::Relaxed) < 2;
        assert!(send_alone(pending, &stop, || true));
        assert_eq!(checks.load(Ordering::Relaxed), 3);

        stop.store(true, Ordering::Relaxed);
        let mut sent = false;
        assert!(!send_alone(
            || true,
            &stop,
            || {
                sent = true;
                true
            }
        ));
        assert!(!sent);
    }
}
