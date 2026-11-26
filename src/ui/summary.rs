//! Projects detailed runtime events into a compact interactive transcript.

mod activity;

use activity::{ActiveActivity, ActivityStack, DurableActivity, counted, subagent_line};
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use super::renderer::format_duration;
use super::{OutputStyle, ReplRenderer};
use crate::interpreter::{ActivityKind, CommandOutcome, InterpreterEvent, TurnOutcome};

/// Selects how much of a submission's activity stays on screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationMode {
    /// Folds agent activity into a transient stack and a closing summary.
    CompactAgentTurn,
    /// Prints every event as a durable line.
    Detailed,
}

/// Says where the closing summary sends the user for the full trace.
///
/// The right pointer depends on how the interface was launched: `/show` only
/// exists inside the REPL, a one-shot run against a stored session can be
/// replayed with `ansi sessions show`, and an ephemeral run keeps nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DetailHint {
    /// Names the `/show TURN` command available at the interactive prompt.
    ReplShow,
    /// Names `ansi sessions show SESSION --turn TURN` for a stored session.
    SessionsShow {
        /// Stores the shell-quoted session name or short identifier.
        session: String,
    },
    /// Omits the pointer because the turn cannot be replayed afterwards.
    Omitted,
}

impl DetailHint {
    fn rendered(&self, turn: u64) -> Option<String> {
        match self {
            Self::ReplShow => Some(format!("/show {turn} for details")),
            Self::SessionsShow { session } => Some(format!(
                "ansi sessions show {session} --turn {turn} for details"
            )),
            Self::Omitted => None,
        }
    }
}

/// Renders interpreter events for a person, compacting agent turns.
///
/// # Examples
///
/// ```
/// use ansi::interpreter::{InterpreterEvent, TurnOutcome};
/// use ansi::ui::{HumanTurnPresenter, OutputStyle, PresentationMode};
///
/// let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Plain);
/// presenter.begin_submission(12, PresentationMode::CompactAgentTurn)?;
/// presenter.render(&InterpreterEvent::AssistantText("Done.".into()))?;
/// presenter.finish_turn(TurnOutcome::Succeeded)?;
/// let output = String::from_utf8(presenter.into_inner()?).unwrap();
/// assert!(output.contains("Done."));
/// assert!(output.contains("/show 12 for details"));
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct HumanTurnPresenter<W> {
    renderer: ReplRenderer<W>,
    mode: PresentationMode,
    digest: Option<TurnDigest>,
    hint: DetailHint,
    durable_plain_activity: bool,
    plain_activity: Option<ActivityKind>,
    command_expanded: bool,
}

impl<W: Write> HumanTurnPresenter<W> {
    /// Creates a presenter that starts in detailed mode at `turn` and points
    /// summaries at `/show`.
    pub fn new(writer: W, turn: u64, style: OutputStyle) -> Self {
        Self {
            renderer: ReplRenderer::new(writer, turn, style),
            mode: PresentationMode::Detailed,
            digest: None,
            hint: DetailHint::ReplShow,
            durable_plain_activity: false,
            plain_activity: None,
            command_expanded: false,
        }
    }

    /// Selects where the closing summary sends the user for details.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::interpreter::{InterpreterEvent, TurnOutcome};
    /// use ansi::ui::{DetailHint, HumanTurnPresenter, OutputStyle, PresentationMode};
    ///
    /// let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Plain)
    ///     .with_detail_hint(DetailHint::Omitted);
    /// presenter.begin_submission(1, PresentationMode::CompactAgentTurn)?;
    /// presenter.finish_turn(TurnOutcome::Succeeded)?;
    /// let output = String::from_utf8(presenter.into_inner()?).unwrap();
    /// assert!(!output.contains("for details"));
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn with_detail_hint(mut self, hint: DetailHint) -> Self {
        self.hint = hint;
        self
    }

    /// Uses the painted terminal's geometry and abandons stale cursor ownership after resume.
    pub(crate) fn with_terminal(
        mut self,
        stream: &impl AsFd,
        invalidated: Arc<AtomicBool>,
    ) -> Self {
        self.renderer = self.renderer.with_terminal(stream, invalidated);
        self
    }

    /// Keeps shell activity inspectable when stderr is redirected.
    pub(super) fn with_durable_plain_activity(mut self) -> Self {
        self.durable_plain_activity = true;
        self
    }

    /// Keeps the visible completed tail when a shell caller reaches its final answer.
    /// Returns whether any completed activity rows were retained.
    pub(super) fn retain_completed_activity(&mut self) -> io::Result<bool> {
        let Some(digest) = &mut self.digest else {
            self.renderer.flush()?;
            return Ok(false);
        };
        let lines = digest
            .activities
            .take_completed_rows(self.renderer.visible_activity_rows());
        let had_activity = !lines.is_empty();
        self.renderer.retain_activity_stack(&lines)?;
        Ok(had_activity)
    }

    /// Aligns terminal answers with tool results while preserving stdout for pipelines.
    pub(super) fn render_shell_answer(&mut self, text: &str) -> io::Result<()> {
        if let Some(digest) = &mut self.digest {
            digest.activities.clear();
        }
        self.renderer.render_shell_answer(text)
    }

    /// Separates a completed turn from the next shell prompt.
    pub(super) fn blank_line(&mut self) -> io::Result<()> {
        self.renderer.blank_line()
    }

    /// Starts rendering one submission under its turn number.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if pending output of the previous turn cannot be finished.
    pub fn begin_submission(&mut self, turn: u64, mode: PresentationMode) -> io::Result<()> {
        self.renderer.set_turn(turn)?;
        self.mode = mode;
        self.plain_activity = None;
        self.command_expanded = false;
        self.digest = match mode {
            PresentationMode::CompactAgentTurn => Some(TurnDigest::new(turn)),
            PresentationMode::Detailed => None,
        };
        Ok(())
    }

    /// Renders one interpreter event in the current mode.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the underlying writer fails.
    pub fn render(&mut self, output: &InterpreterEvent) -> io::Result<()> {
        match self.mode {
            PresentationMode::Detailed => self.renderer.render(output),
            PresentationMode::CompactAgentTurn => self.render_compact(output),
        }
    }

    /// Reveals the full active shell command once in the transcript.
    pub(crate) fn expand_command(&mut self) -> io::Result<()> {
        if self.command_expanded {
            return Ok(());
        }
        let Some(digest) = &self.digest else {
            return Ok(());
        };
        let Some(ActiveActivity::Command {
            command,
            elapsed_millis: _elapsed_millis,
        }) = &digest.activities.active
        else {
            return Ok(());
        };
        self.renderer.render_expanded_command(command)?;
        self.command_expanded = true;
        Ok(())
    }

    /// Closes the submission, printing the compact summary when one was collected.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the underlying writer fails.
    pub fn finish_turn(&mut self, completion: TurnOutcome) -> io::Result<()> {
        match self.mode {
            PresentationMode::Detailed => self.renderer.flush(),
            PresentationMode::CompactAgentTurn => {
                self.renderer.flush()?;
                let Some(digest) = self.digest.take() else {
                    return self.renderer.flush();
                };
                let elapsed_millis = digest
                    .started
                    .elapsed()
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64;
                let summary = digest.summary(completion, elapsed_millis, &self.hint);
                self.renderer.render(&InterpreterEvent::Status(summary))?;
                self.renderer.flush()
            }
        }
    }

    /// Finishes any streamed line and flushes the writer.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the underlying writer fails.
    pub fn flush(&mut self) -> io::Result<()> {
        self.renderer.flush()
    }

    /// Finishes pending output and returns the underlying writer.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the pending streamed line cannot be finished.
    pub fn into_inner(self) -> io::Result<W> {
        self.renderer.into_inner()
    }

    fn render_compact(&mut self, output: &InterpreterEvent) -> io::Result<()> {
        let transient_activity = self.renderer.can_render_activity();
        let durable_plain_activity = self.durable_plain_activity && !transient_activity;
        let Some(digest) = self.digest.as_mut() else {
            return self.renderer.render(output);
        };
        match output {
            InterpreterEvent::TurnStarted { turn: _, input: _ }
            | InterpreterEvent::ActionFinished(_) => Ok(()),
            InterpreterEvent::TurnFinished {
                turn: _,
                outcome: _,
                steps,
                elapsed_millis: _,
            } => {
                digest.model_steps = *steps;
                Ok(())
            }
            InterpreterEvent::AssistantText(_text) => {
                digest.activities.clear();
                self.renderer.render(output)
            }
            InterpreterEvent::AssistantDelta(text) => {
                if text.is_empty() {
                    return Ok(());
                }
                digest.activities.clear();
                self.renderer.render(output)
            }
            InterpreterEvent::ReasoningDelta(_) => Ok(()),
            InterpreterEvent::ShellCommand(command) => {
                self.command_expanded = false;
                digest.activities.start_command(command.clone());
                if durable_plain_activity {
                    self.renderer.render(output)?;
                }
                let lines = digest.activities.rendered();
                self.renderer.render_transient_stack(&lines)
            }
            InterpreterEvent::CommandResult(result) => {
                digest.commands_run = digest.commands_run.saturating_add(1);
                let failed = match result.outcome {
                    CommandOutcome::Succeeded => false,
                    CommandOutcome::Failed
                    | CommandOutcome::TimedOut
                    | CommandOutcome::Signalled => true,
                };
                if !failed {
                    if durable_plain_activity {
                        self.renderer.render(output)?;
                    }
                    digest
                        .activities
                        .finish_command(result.duration_millis, result.outcome);
                    let lines = digest.activities.rendered();
                    return self.renderer.render_transient_stack(&lines);
                }
                digest.commands_failed = digest.commands_failed.saturating_add(1);
                if transient_activity {
                    digest
                        .activities
                        .finish_command(result.duration_millis, result.outcome);
                    let lines = digest.activities.rendered();
                    return self.renderer.render_transient_stack(&lines);
                }
                let command = digest.activities.take_command();
                if !durable_plain_activity && let Some(command) = command {
                    self.renderer
                        .render(&InterpreterEvent::ShellCommand(command))?;
                }
                let mut result = result.clone();
                result.excerpt.clear();
                self.renderer
                    .render(&InterpreterEvent::CommandResult(result))?;
                let lines = digest.activities.rendered();
                self.renderer.render_transient_stack(&lines)
            }
            InterpreterEvent::Activity(activity) => {
                digest.activities.observe(*activity);
                if durable_plain_activity && self.plain_activity != Some(activity.kind) {
                    let status = match activity.kind {
                        ActivityKind::Thinking { attempt: 1 } => String::from("◌ thinking…"),
                        ActivityKind::Thinking { attempt } => {
                            format!("◌ thinking · attempt {attempt}…")
                        }
                        ActivityKind::Running => String::from("◌ running…"),
                    };
                    self.renderer.render(&InterpreterEvent::Status(status))?;
                    self.plain_activity = Some(activity.kind);
                }
                let lines = digest.activities.rendered();
                self.renderer.render_transient_stack(&lines)
            }
            InterpreterEvent::Subagents(activity) => {
                digest.activities.subagents = subagent_line(*activity);
                let lines = digest.activities.rendered();
                self.renderer.render_transient_stack(&lines)
            }
            InterpreterEvent::ActivityFinished(activity) => {
                digest.activities.finish(*activity);
                self.plain_activity = None;
                let lines = digest.activities.rendered();
                self.renderer.render_transient_stack(&lines)
            }
            InterpreterEvent::FileEdited(path) => {
                digest.edited_files.insert(path.clone());
                if durable_plain_activity {
                    self.renderer.render(output)?;
                }
                let lines = digest.activities.rendered();
                self.renderer.render_transient_stack(&lines)
            }
            InterpreterEvent::ActionStarted(summary) => {
                digest.activities.start_action(summary);
                if durable_plain_activity {
                    self.renderer.render(output)?;
                }
                let lines = digest.activities.rendered();
                self.renderer.render_transient_stack(&lines)
            }
            InterpreterEvent::Status(status) => {
                digest.activities.start_status(status.clone());
                if durable_plain_activity {
                    self.renderer.render(output)?;
                }
                let lines = digest.activities.rendered();
                self.renderer.render_transient_stack(&lines)
            }
            InterpreterEvent::Inspection(_inspection) => {
                digest.activities.clear();
                self.renderer.render(output)
            }
            InterpreterEvent::Notice(_notice) => {
                digest.activities.clear();
                self.renderer.render(output)
            }
            InterpreterEvent::Error(_error) => {
                let activity = digest.activities.take_durable_active();
                match activity {
                    Some(DurableActivity::Command(_)) | Some(DurableActivity::Status(_))
                        if durable_plain_activity => {}
                    Some(DurableActivity::Command(command)) => {
                        self.renderer
                            .render(&InterpreterEvent::ShellCommand(command))?;
                    }
                    Some(DurableActivity::Status(status)) => {
                        self.renderer.render(&InterpreterEvent::Status(status))?;
                    }
                    None => {}
                }
                self.renderer.render(output)?;
                let lines = digest.activities.rendered();
                self.renderer.render_transient_stack(&lines)
            }
        }
    }
}

struct TurnDigest {
    turn: u64,
    started: Instant,
    model_steps: usize,
    commands_run: usize,
    commands_failed: usize,
    edited_files: BTreeSet<PathBuf>,
    activities: ActivityStack,
}

impl TurnDigest {
    fn new(turn: u64) -> Self {
        Self {
            turn,
            started: Instant::now(),
            model_steps: 0,
            commands_run: 0,
            commands_failed: 0,
            edited_files: BTreeSet::new(),
            activities: ActivityStack::new(),
        }
    }

    fn summary(&self, completion: TurnOutcome, elapsed_millis: u64, hint: &DetailHint) -> String {
        let mut segments = Vec::new();
        if self.model_steps != 0 {
            segments.push(counted(self.model_steps, "step", "steps"));
        }
        if !self.edited_files.is_empty() {
            segments.push(counted(
                self.edited_files.len(),
                "file edited",
                "files edited",
            ));
        }
        if self.commands_run != 0 {
            let passed = self.commands_run.saturating_sub(self.commands_failed);
            if passed != 0 {
                segments.push(counted(passed, "command passed", "commands passed"));
            }
            if self.commands_failed != 0 {
                segments.push(counted(
                    self.commands_failed,
                    "command failed",
                    "commands failed",
                ));
            }
        }
        segments.push(format_duration(elapsed_millis));
        let marker = match completion {
            TurnOutcome::Succeeded => "✓ ",
            TurnOutcome::Failed => "✗ ",
            TurnOutcome::Blocked => "○ blocked after ",
            TurnOutcome::Cancelled => "○ cancelled after ",
        };
        if let Some(hint) = hint.rendered(self.turn) {
            segments.push(hint);
        }
        format!("{marker}{}", segments.join(" · "))
    }
}

#[cfg(test)]
mod tests;
