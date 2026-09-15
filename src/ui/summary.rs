//! Projects detailed runtime events into a compact interactive transcript.

use crate::interpreter::ActionSummary;
use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use super::renderer::format_duration;
use super::{
    ActivityKind, CommandOutcome, InterpreterActivity, InterpreterEvent, OutputStyle, ReplRenderer,
    TurnOutcome,
};

const MAX_TRANSIENT_ACTIVITY_ROWS: usize = 5;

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
/// use ansi::ui::{
///     HumanTurnPresenter, InterpreterEvent, OutputStyle, PresentationMode, TurnOutcome,
/// };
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
    /// use ansi::ui::{
    ///     DetailHint, HumanTurnPresenter, InterpreterEvent, OutputStyle, PresentationMode,
    ///     TurnOutcome,
    /// };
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
    pub(super) fn retain_completed_activity(&mut self) -> io::Result<()> {
        let Some(digest) = &mut self.digest else {
            return self.renderer.flush();
        };
        let lines = digest
            .activities
            .take_completed_rows(self.renderer.visible_activity_rows());
        self.renderer.retain_activity_stack(&lines)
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

struct ActivityStack {
    completed: VecDeque<CompletedActivity>,
    hidden: usize,
    active: Option<ActiveActivity>,
    subagents: Option<String>,
}

impl ActivityStack {
    const fn new() -> Self {
        Self {
            completed: VecDeque::new(),
            hidden: 0,
            active: None,
            subagents: None,
        }
    }

    fn clear(&mut self) {
        self.completed.clear();
        self.hidden = 0;
        self.active = None;
    }

    fn push_completed(&mut self, activity: CompletedActivity) {
        if self.completed.len() >= MAX_TRANSIENT_ACTIVITY_ROWS {
            let _oldest = self.completed.pop_front();
            self.hidden = self.hidden.saturating_add(1);
        }
        self.completed.push_back(activity);
    }

    fn start_action(&mut self, summary: &ActionSummary) {
        self.active = Some(ActiveActivity::Status {
            active: summary.started(),
            completed: Some(summary.completed()),
            elapsed_millis: 0,
        });
    }

    fn start_status(&mut self, status: String) {
        self.active = Some(ActiveActivity::Status {
            active: status,
            completed: None,
            elapsed_millis: 0,
        });
    }

    fn start_command(&mut self, command: String) {
        self.active = Some(ActiveActivity::Command {
            command,
            elapsed_millis: 0,
        });
    }

    fn observe(&mut self, activity: InterpreterActivity) {
        match activity.kind {
            ActivityKind::Thinking { attempt } => {
                self.active = Some(ActiveActivity::Thinking {
                    attempt,
                    elapsed_millis: activity.elapsed_millis,
                });
            }
            ActivityKind::Running => {
                let Some(active) = &mut self.active else {
                    self.active = Some(ActiveActivity::Status {
                        active: String::from("running"),
                        completed: Some(String::from("ran")),
                        elapsed_millis: activity.elapsed_millis,
                    });
                    return;
                };
                match active {
                    ActiveActivity::Status {
                        active: _active,
                        completed: _completed,
                        elapsed_millis,
                    } => {
                        *elapsed_millis = activity.elapsed_millis;
                        return;
                    }
                    ActiveActivity::Command {
                        command: _command,
                        elapsed_millis,
                    } => {
                        *elapsed_millis = activity.elapsed_millis;
                        return;
                    }
                    ActiveActivity::Thinking {
                        attempt: _attempt,
                        elapsed_millis: _elapsed_millis,
                    } => {}
                }
                self.active = Some(ActiveActivity::Status {
                    active: String::from("running"),
                    completed: Some(String::from("ran")),
                    elapsed_millis: activity.elapsed_millis,
                });
            }
        }
    }

    fn finish(&mut self, activity: InterpreterActivity) {
        match activity.kind {
            ActivityKind::Thinking { attempt } => {
                self.active = Some(ActiveActivity::Thinking {
                    attempt,
                    elapsed_millis: activity.elapsed_millis,
                });
            }
            ActivityKind::Running => self.finish_running(activity.elapsed_millis),
        }
    }

    fn finish_running(&mut self, elapsed_millis: u64) {
        let Some(active) = &mut self.active else {
            return;
        };
        let completed = match active {
            ActiveActivity::Status {
                active: _active,
                completed,
                elapsed_millis: active_elapsed_millis,
            } => {
                *active_elapsed_millis = elapsed_millis;
                completed.take()
            }
            ActiveActivity::Command {
                command: _command,
                elapsed_millis: active_elapsed_millis,
            } => {
                *active_elapsed_millis = elapsed_millis;
                return;
            }
            ActiveActivity::Thinking {
                attempt: _attempt,
                elapsed_millis: _elapsed_millis,
            } => return,
        };
        self.active = None;
        if let Some(label) = completed {
            self.push_completed(CompletedActivity {
                label: format!("✓ {label}"),
                elapsed_millis,
            });
        }
    }

    fn finish_command(&mut self, elapsed_millis: u64, outcome: CommandOutcome) {
        let Some(ActiveActivity::Command {
            command,
            elapsed_millis: _active_elapsed_millis,
        }) = &self.active
        else {
            return;
        };
        let label = match outcome {
            CommandOutcome::Succeeded => format!("✓ ran · $ {command}"),
            CommandOutcome::Failed | CommandOutcome::TimedOut | CommandOutcome::Signalled => {
                format!("✗ failed · $ {command}")
            }
        };
        self.active = None;
        self.push_completed(CompletedActivity {
            label,
            elapsed_millis,
        });
    }

    fn take_command(&mut self) -> Option<String> {
        let Some(ActiveActivity::Command {
            command,
            elapsed_millis: _elapsed_millis,
        }) = &self.active
        else {
            return None;
        };
        let command = command.clone();
        self.active = None;
        Some(command)
    }

    fn take_durable_active(&mut self) -> Option<DurableActivity> {
        let active = self.active.take();
        match active {
            Some(ActiveActivity::Command {
                command,
                elapsed_millis: _elapsed_millis,
            }) => Some(DurableActivity::Command(command)),
            Some(ActiveActivity::Status {
                active,
                completed: _completed,
                elapsed_millis: _elapsed_millis,
            }) => Some(DurableActivity::Status(active)),
            Some(ActiveActivity::Thinking {
                attempt: _attempt,
                elapsed_millis: _elapsed_millis,
            }) => None,
            None => None,
        }
    }

    fn rendered(&self) -> Vec<String> {
        let active_rows =
            usize::from(self.active.is_some()) + usize::from(self.subagents.is_some());
        let visible_completed = if self.hidden == 0
            && self.completed.len().saturating_add(active_rows) <= MAX_TRANSIENT_ACTIVITY_ROWS
        {
            self.completed.len()
        } else {
            MAX_TRANSIENT_ACTIVITY_ROWS
                .saturating_sub(1)
                .saturating_sub(active_rows)
        };
        let skipped = self.completed.len().saturating_sub(visible_completed);
        let hidden = self.hidden.saturating_add(skipped);
        let mut lines = Vec::new();
        if hidden != 0 {
            let noun = if hidden == 1 { "action" } else { "actions" };
            lines.push(format!("… {hidden} earlier {noun}"));
        }
        let mut remaining_to_skip = skipped;
        for activity in &self.completed {
            if remaining_to_skip != 0 {
                remaining_to_skip = remaining_to_skip.saturating_sub(1);
                continue;
            }
            lines.push(activity.rendered());
        }
        if let Some(subagents) = &self.subagents {
            lines.push(subagents.clone());
        }
        if let Some(active) = &self.active {
            lines.push(active.rendered());
        }
        lines
    }

    fn take_completed_rows(&mut self, visible_rows: usize) -> Vec<String> {
        let mut lines = self.rendered();
        let hidden_rows = lines.len().saturating_sub(visible_rows);
        lines.drain(..hidden_rows);
        if self.active.is_some() {
            lines.pop();
        }
        self.clear();
        lines
    }
}

fn subagent_line(activity: crate::interpreter::SubagentActivity) -> Option<String> {
    let crate::interpreter::SubagentActivity {
        running,
        queued,
        completed,
        failed,
        cancelled,
    } = activity;
    let total = running + queued + completed + failed + cancelled;
    if total == 0 {
        return None;
    }
    let mut line = format!("◌ {}", counted(total, "subagent", "subagents"));
    for (count, label) in [
        (running, "running"),
        (queued, "queued"),
        (completed, "completed"),
        (failed, "failed"),
        (cancelled, "cancelled"),
    ] {
        if count != 0 {
            line.push_str(&format!(" · {count} {label}"));
        }
    }
    Some(line)
}

struct CompletedActivity {
    label: String,
    elapsed_millis: u64,
}

impl CompletedActivity {
    fn rendered(&self) -> String {
        let elapsed = activity_elapsed(self.elapsed_millis);
        format!("{}{elapsed}", self.label)
    }
}

enum ActiveActivity {
    Thinking {
        attempt: usize,
        elapsed_millis: u64,
    },
    Status {
        active: String,
        completed: Option<String>,
        elapsed_millis: u64,
    },
    Command {
        command: String,
        elapsed_millis: u64,
    },
}

enum DurableActivity {
    Command(String),
    Status(String),
}

impl ActiveActivity {
    fn rendered(&self) -> String {
        match self {
            Self::Thinking {
                attempt: 1,
                elapsed_millis,
            } => {
                let elapsed = activity_elapsed(*elapsed_millis);
                format!("◌ thinking{elapsed}")
            }
            Self::Thinking {
                attempt,
                elapsed_millis,
            } => {
                let elapsed = activity_elapsed(*elapsed_millis);
                format!("◌ thinking · attempt {attempt}{elapsed}")
            }
            Self::Status {
                active,
                completed: _completed,
                elapsed_millis,
            } => {
                let elapsed = activity_elapsed(*elapsed_millis);
                format!("◌ {active}{elapsed}")
            }
            Self::Command {
                command,
                elapsed_millis,
            } => {
                let elapsed = activity_elapsed(*elapsed_millis);
                format!("◌ running · $ {command}{elapsed}")
            }
        }
    }
}

fn activity_elapsed(elapsed_millis: u64) -> String {
    if elapsed_millis < 1_000 {
        return String::new();
    }
    format!(" · {}s", elapsed_millis / 1_000)
}

fn counted(count: usize, singular: &str, plural: &str) -> String {
    let noun = if count == 1 { singular } else { plural };
    format!("{count} {noun}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{CommandResult, InterpreterEvent};

    #[test]
    fn subagent_counts_share_the_activity_stack_with_the_running_command() {
        use crate::interpreter::SubagentActivity;
        let counts = SubagentActivity {
            running: 2,
            completed: 1,
            ..SubagentActivity::default()
        };
        assert_eq!(
            subagent_line(counts).as_deref(),
            Some("◌ 3 subagents · 2 running · 1 completed")
        );
        assert_eq!(subagent_line(SubagentActivity::default()), None);
        let mut stack = ActivityStack::new();
        stack.start_command("ansi wait child".to_owned());
        stack.subagents = subagent_line(counts);
        let lines = stack.rendered();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "◌ 3 subagents · 2 running · 1 completed");
        assert!(lines[1].contains("ansi wait child"));
        stack.observe(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 1000,
        });
        assert_eq!(stack.rendered()[0], lines[0]);
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
        presenter
            .begin_submission(1, PresentationMode::CompactAgentTurn)
            .unwrap();
        presenter
            .render(&InterpreterEvent::ShellCommand("ansi wait child".into()))
            .unwrap();
        presenter
            .render(&InterpreterEvent::Subagents(counts))
            .unwrap();
        presenter
            .render(&InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 1000,
            }))
            .unwrap();
        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert!(output.contains("◌ 3 subagents · 2 running · 1 completed"));
        assert!(output.contains("running · $ ansi wait child"));
        assert_eq!(
            subagent_line(SubagentActivity {
                queued: 1,
                failed: 1,
                cancelled: 1,
                ..SubagentActivity::default()
            })
            .as_deref(),
            Some("◌ 3 subagents · 1 queued · 1 failed · 1 cancelled")
        );
    }

    #[test]
    fn expansion_reveals_each_active_command_once_without_truncation() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Plain);
        presenter
            .begin_submission(1, PresentationMode::CompactAgentTurn)
            .unwrap();
        presenter.expand_command().unwrap();
        let command = format!("printf '{}'\nprintf second", "x".repeat(200));
        presenter
            .render(&InterpreterEvent::ShellCommand(command.clone()))
            .unwrap();
        presenter.expand_command().unwrap();
        presenter.expand_command().unwrap();
        presenter
            .render(&InterpreterEvent::CommandResult(command_result(
                CommandOutcome::Succeeded,
            )))
            .unwrap();
        presenter.expand_command().unwrap();
        presenter
            .render(&InterpreterEvent::ShellCommand("printf third".into()))
            .unwrap();
        presenter.expand_command().unwrap();
        presenter.finish_turn(TurnOutcome::Succeeded).unwrap();
        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert!(output.contains(&format!("$ printf '{}'", "x".repeat(200))));
        assert_eq!(output.matches("printf second").count(), 1);
        assert_eq!(output.matches("printf third").count(), 1);
    }

    fn command_result(outcome: CommandOutcome) -> CommandResult {
        CommandResult {
            outcome,
            exit_code: match outcome {
                CommandOutcome::Succeeded => Some(0),
                CommandOutcome::Failed => Some(1),
                CommandOutcome::TimedOut | CommandOutcome::Signalled => None,
            },
            duration_millis: 20,
            captured_lines: 1,
            capture_truncated: false,
            excerpt: vec![String::from("result")],
        }
    }

    #[test]
    fn shell_activity_falls_back_to_durable_output_when_terminal_geometry_is_unknown() {
        for terminal_first in [false, true] {
            let file = tempfile::tempfile().unwrap();
            let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
            if terminal_first {
                presenter = presenter
                    .with_terminal(&file, Arc::new(AtomicBool::new(false)))
                    .with_durable_plain_activity();
            } else {
                presenter = presenter
                    .with_durable_plain_activity()
                    .with_terminal(&file, Arc::new(AtomicBool::new(false)));
            }
            presenter
                .begin_submission(1, PresentationMode::CompactAgentTurn)
                .unwrap();
            presenter
                .render(&InterpreterEvent::ShellCommand(String::from("cargo test")))
                .unwrap();
            presenter
                .render(&InterpreterEvent::CommandResult(command_result(
                    CommandOutcome::Failed,
                )))
                .unwrap();
            presenter.retain_completed_activity().unwrap();
            presenter.finish_turn(TurnOutcome::Failed).unwrap();
            let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
            assert_eq!(output.matches("$ cargo test").count(), 1, "{output:?}");
            assert!(output.contains("failed · exit 1"), "{output:?}");
            assert!(!output.contains("\x1b[1A"), "{output:?}");
            assert!(!output.contains("\x1b[2K"), "{output:?}");
            assert!(!output.contains("result"), "{output:?}");
        }
    }

    #[test]
    fn final_activity_keeps_the_last_visible_boundary_on_short_terminals_and_errors() {
        struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

        impl Write for Captured {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        for (rows, completion, grow) in [
            (3, TurnOutcome::Succeeded, false),
            (3, TurnOutcome::Succeeded, true),
            (24, TurnOutcome::Failed, false),
        ] {
            let terminal = nix::pty::openpty(
                Some(&nix::pty::Winsize {
                    ws_row: rows,
                    ws_col: 80,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                }),
                None,
            )
            .unwrap();
            let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut presenter =
                HumanTurnPresenter::new(Captured(Arc::clone(&bytes)), 1, OutputStyle::Ansi)
                    .with_terminal(&terminal.slave, Arc::new(AtomicBool::new(false)));
            presenter
                .begin_submission(1, PresentationMode::CompactAgentTurn)
                .unwrap();
            for command in ["one", "two", "three"] {
                presenter
                    .render(&InterpreterEvent::ShellCommand(command.into()))
                    .unwrap();
                presenter
                    .render(&InterpreterEvent::CommandResult(command_result(
                        CommandOutcome::Succeeded,
                    )))
                    .unwrap();
            }
            presenter
                .render(&InterpreterEvent::Activity(InterpreterActivity {
                    kind: ActivityKind::Thinking { attempt: 1 },
                    elapsed_millis: 0,
                }))
                .unwrap();
            if completion == TurnOutcome::Failed {
                presenter
                    .render(&InterpreterEvent::Error(String::from(
                        "model connection failed",
                    )))
                    .unwrap();
            }
            if grow {
                rustix::termios::tcsetwinsize(
                    &terminal.slave,
                    rustix::termios::Winsize {
                        ws_row: 24,
                        ws_col: 80,
                        ws_xpixel: 0,
                        ws_ypixel: 0,
                    },
                )
                .unwrap();
                presenter
                    .render(&InterpreterEvent::TurnFinished {
                        turn: 1,
                        outcome: completion,
                        steps: 1,
                        elapsed_millis: 1,
                    })
                    .unwrap();
            }
            let offset = bytes.lock().unwrap().len();
            presenter.retain_completed_activity().unwrap();
            presenter.finish_turn(completion).unwrap();
            let output = String::from_utf8(bytes.lock().unwrap()[offset..].to_vec()).unwrap();
            assert_eq!(output.matches("✓ ran · $ three").count(), 1, "{output:?}");
            assert!(!output.contains("thinking"), "{output:?}");
            if rows == 3 {
                assert!(!output.contains("✓ ran · $ one"), "{output:?}");
                assert!(!output.contains("✓ ran · $ two"), "{output:?}");
            } else {
                assert_eq!(output.matches("✓ ran · $ one").count(), 1, "{output:?}");
                assert_eq!(output.matches("✓ ran · $ two").count(), 1, "{output:?}");
            }
        }
    }

    #[test]
    fn compact_turn_keeps_the_answer_and_one_summary() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
        presenter
            .begin_submission(12, PresentationMode::CompactAgentTurn)
            .unwrap();
        let events = [
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 0,
            }),
            InterpreterEvent::ActionStarted(ActionSummary::Read {
                path: String::from("src/parser.rs"),
            }),
            InterpreterEvent::ShellCommand(String::from("cargo test parser")),
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 1_200,
            }),
            InterpreterEvent::CommandResult(command_result(CommandOutcome::Succeeded)),
            InterpreterEvent::FileEdited(PathBuf::from("src/parser.rs")),
            InterpreterEvent::AssistantDelta(String::from("Fixed it.")),
            InterpreterEvent::TurnFinished {
                turn: 12,
                outcome: TurnOutcome::Succeeded,
                steps: 1,
                elapsed_millis: 14,
            },
        ];
        for event in &events {
            presenter.render(event).unwrap();
        }
        presenter.finish_turn(TurnOutcome::Succeeded).unwrap();

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert!(output.contains("Fixed it."));
        assert!(
            output.contains("✓ 1 step · 1 file edited · 1 command passed"),
            "{output:?}"
        );
        assert!(output.contains("· /show 12 for details"), "{output:?}");
        let answer = output.find("Fixed it.").unwrap();
        let summary = output.find("✓ 1 step").unwrap();
        assert!(answer < summary);
        assert!(!output.contains("succeeded"));
        assert!(!output.contains("  > edited"));
    }

    #[test]
    fn compact_turn_keeps_completed_actions_above_the_current_activity() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
        presenter
            .begin_submission(12, PresentationMode::CompactAgentTurn)
            .unwrap();
        let events = [
            InterpreterEvent::ActionStarted(ActionSummary::Read {
                path: String::from("src/parser.rs"),
            }),
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 0,
            }),
            InterpreterEvent::ActivityFinished(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 40,
            }),
            InterpreterEvent::ActionStarted(ActionSummary::Search {
                pattern: String::from("parse_error"),
            }),
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 0,
            }),
            InterpreterEvent::ActivityFinished(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 80,
            }),
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 0,
            }),
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 2_000,
            }),
        ];
        for event in &events {
            presenter.render(event).unwrap();
        }

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert!(
            output.contains(concat!(
                "✓ read src/parser.rs\x1b[0m\r\n",
                "\r\x1b[2K\x1b[2m   ✓ searched for parse_error\x1b[0m\r\n",
                "\r\x1b[2K\x1b[2m   ◌ thinking · 2s"
            )),
            "{output:?}"
        );
    }

    #[test]
    fn compact_turn_caps_the_transient_stack_at_five_rows() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
        presenter
            .begin_submission(12, PresentationMode::CompactAgentTurn)
            .unwrap();
        for index in 1..=6 {
            presenter
                .render(&InterpreterEvent::ActionStarted(ActionSummary::Read {
                    path: format!("src/file_{index}.rs"),
                }))
                .unwrap();
            presenter
                .render(&InterpreterEvent::ActivityFinished(InterpreterActivity {
                    kind: ActivityKind::Running,
                    elapsed_millis: 20,
                }))
                .unwrap();
        }
        presenter
            .render(&InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 0,
            }))
            .unwrap();

        let digest = presenter.digest.as_ref().unwrap();
        assert_eq!(digest.activities.completed.len(), 5);
        assert_eq!(digest.activities.hidden, 1);

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        let collapsed = output.rfind("… 3 earlier actions").unwrap();
        let visible = &output[collapsed..];
        assert!(!visible.contains("file_1.rs"));
        assert!(!visible.contains("file_2.rs"));
        assert!(!visible.contains("file_3.rs"));
        assert!(visible.contains("file_4.rs"));
        assert!(visible.contains("file_5.rs"));
        assert!(visible.contains("file_6.rs"));
        assert!(visible.contains("◌ thinking"));
    }

    #[test]
    fn compact_turn_retains_a_timed_capability_above_thinking() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
        presenter
            .begin_submission(12, PresentationMode::CompactAgentTurn)
            .unwrap();
        let events = [
            InterpreterEvent::ActionStarted(ActionSummary::Capability {
                tool: String::from("project.lookup_ticket"),
            }),
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 0,
            }),
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 2_000,
            }),
            InterpreterEvent::ActivityFinished(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 2_200,
            }),
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 0,
            }),
        ];
        for event in &events {
            presenter.render(event).unwrap();
        }

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert!(
            output.contains(concat!(
                "✓ used capability project.lookup_ticket · 2s\x1b[0m\r\n",
                "\r\x1b[2K\x1b[2m   ◌ thinking"
            )),
            "{output:?}"
        );
    }

    #[test]
    fn compact_command_failures_join_the_stack_and_retain_evidence_for_details() {
        for (outcome, expected) in [
            (
                CommandOutcome::Failed,
                "failed · exit 1 · 140ms · 30 lines captured",
            ),
            (
                CommandOutcome::TimedOut,
                "timed out · 140ms · 30 lines captured",
            ),
            (
                CommandOutcome::Signalled,
                "terminated by signal · 140ms · 30 lines captured",
            ),
        ] {
            for (style, durable_plain) in [
                (OutputStyle::Ansi, false),
                (OutputStyle::Monochrome, false),
                (OutputStyle::Monochrome, true),
                (OutputStyle::Plain, false),
                (OutputStyle::Plain, true),
            ] {
                let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, style);
                if durable_plain {
                    presenter = presenter.with_durable_plain_activity();
                }
                presenter
                    .begin_submission(1, PresentationMode::CompactAgentTurn)
                    .unwrap();
                presenter
                    .render(&InterpreterEvent::ShellCommand(String::from("cargo test")))
                    .unwrap();
                let mut result = command_result(outcome);
                result.duration_millis = 140;
                result.captured_lines = 30;
                result.excerpt = vec![String::from("Retained failure evidence")];
                let event = InterpreterEvent::CommandResult(result);
                presenter.render(&event).unwrap();
                presenter
                    .render(&InterpreterEvent::Activity(InterpreterActivity {
                        kind: ActivityKind::Thinking { attempt: 1 },
                        elapsed_millis: 0,
                    }))
                    .unwrap();
                presenter.finish_turn(TurnOutcome::Failed).unwrap();

                let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
                assert!(output.contains("$ cargo test"), "{output:?}");
                match style {
                    OutputStyle::Ansi | OutputStyle::Monochrome => {
                        assert!(!output.contains(expected), "{output:?}");
                        let start = output.rfind("✗ failed · $ cargo test").unwrap();
                        let mut rows = output[start..].split("\r\n");
                        assert!(rows.next().unwrap().contains("✗ failed · $ cargo test"));
                        assert!(rows.next().unwrap().contains("◌ thinking"), "{output:?}");
                        assert!(!output.contains("$ cargo test\x1b[0m\n"), "{output:?}");
                    }
                    OutputStyle::Plain => {
                        assert!(output.contains(expected), "{output:?}");
                        assert_eq!(output.matches(expected).count(), 1, "{output:?}");
                        assert!(!output.contains("✗ failed · $ cargo test"), "{output:?}");
                    }
                }
                assert!(!output.contains("Retained failure evidence"), "{output:?}");
                assert!(output.contains("✗ 1 command failed"), "{output:?}");
                assert!(output.contains("· /show 1 for details"), "{output:?}");
                assert!(!output.contains("✓ ran · $ cargo test"));

                let mut details = HumanTurnPresenter::new(Vec::new(), 1, style);
                details
                    .begin_submission(1, PresentationMode::Detailed)
                    .unwrap();
                details.render(&event).unwrap();
                let details = String::from_utf8(details.into_inner().unwrap()).unwrap();
                assert!(details.contains(expected), "{details:?}");
                assert!(details.contains("Retained failure evidence"), "{details:?}");
            }
        }
    }

    #[test]
    fn compact_turn_preserves_successful_work_after_a_failed_command() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
        presenter
            .begin_submission(12, PresentationMode::CompactAgentTurn)
            .unwrap();
        let events = [
            InterpreterEvent::ActionStarted(ActionSummary::Read {
                path: String::from("src/parser.rs"),
            }),
            InterpreterEvent::ActivityFinished(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 20,
            }),
            InterpreterEvent::ShellCommand(String::from("cargo test parser")),
            InterpreterEvent::CommandResult(command_result(CommandOutcome::Failed)),
            InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 0,
            }),
        ];
        for event in &events {
            presenter.render(event).unwrap();
        }

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        let retained = output.rfind("✓ read src/parser.rs").unwrap();
        let mut rows = output[retained..].split("\r\n");
        assert!(rows.next().unwrap().contains("✓ read src/parser.rs"));
        assert!(
            rows.next()
                .unwrap()
                .contains("✗ failed · $ cargo test parser"),
            "{output:?}"
        );
        assert!(rows.next().unwrap().contains("◌ thinking"), "{output:?}");
        assert!(!output.contains("failed · exit 1"), "{output:?}");
    }

    #[test]
    fn compact_turn_keeps_failed_tool_identity_with_its_error() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
        presenter
            .begin_submission(12, PresentationMode::CompactAgentTurn)
            .unwrap();
        presenter
            .render(&InterpreterEvent::ActionStarted(
                ActionSummary::Capability {
                    tool: String::from("project.lookup_ticket"),
                },
            ))
            .unwrap();
        presenter
            .render(&InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 0,
            }))
            .unwrap();
        presenter
            .render(&InterpreterEvent::Error(String::from(
                "capability failed (Io)",
            )))
            .unwrap();
        presenter
            .render(&InterpreterEvent::ActivityFinished(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 20,
            }))
            .unwrap();

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        let transient = output
            .find("using capability project.lookup_ticket")
            .unwrap();
        let durable = output
            .rfind("using capability project.lookup_ticket")
            .unwrap();
        let error = output.find("error: capability failed (Io)").unwrap();
        assert!(transient < durable, "{output:?}");
        assert!(durable < error, "{output:?}");
        assert!(
            !output.contains("✓ used capability project.lookup_ticket"),
            "{output:?}"
        );
    }

    #[test]
    fn detailed_submission_retains_the_complete_trace() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
        presenter
            .begin_submission(1, PresentationMode::Detailed)
            .unwrap();
        presenter
            .render(&InterpreterEvent::ShellCommand(String::from("cargo test")))
            .unwrap();
        presenter
            .render(&InterpreterEvent::CommandResult(command_result(
                CommandOutcome::Succeeded,
            )))
            .unwrap();
        presenter.finish_turn(TurnOutcome::Succeeded).unwrap();

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert!(output.contains("$ cargo test"));
        assert!(output.contains("succeeded"));
        assert!(!output.contains("✓ "));
    }

    #[test]
    fn cancellation_summary_reports_where_the_turn_stopped() {
        let mut digest = TurnDigest::new(12);
        digest.model_steps = 4;

        assert_eq!(
            digest.summary(TurnOutcome::Cancelled, 11_000, &DetailHint::ReplShow),
            "○ cancelled after 4 steps · 11s · /show 12 for details"
        );
    }

    #[test]
    fn blocked_summary_distinguishes_an_unmet_prerequisite_from_failure() {
        let mut digest = TurnDigest::new(1);
        digest.model_steps = 2;
        assert_eq!(
            digest.summary(TurnOutcome::Blocked, 1_000, &DetailHint::Omitted),
            "○ blocked after 2 steps · 1s"
        );
    }

    #[test]
    fn one_shot_summary_names_the_sessions_show_command() {
        let mut digest = TurnDigest::new(1);
        digest.model_steps = 3;
        digest.commands_run = 1;

        assert_eq!(
            digest.summary(
                TurnOutcome::Succeeded,
                19,
                &DetailHint::SessionsShow {
                    session: String::from("auth-fix"),
                },
            ),
            "✓ 3 steps · 1 command passed · 19ms · ansi sessions show auth-fix --turn 1 for details"
        );
    }

    #[test]
    fn ephemeral_summary_omits_the_detail_hint() {
        let mut digest = TurnDigest::new(1);
        digest.model_steps = 1;

        assert_eq!(
            digest.summary(TurnOutcome::Succeeded, 19, &DetailHint::Omitted),
            "✓ 1 step · 19ms"
        );
    }
}
