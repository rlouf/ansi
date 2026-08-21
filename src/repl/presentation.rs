//! Projects detailed runtime events into a compact interactive transcript.

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Instant;

use super::output::format_duration;
use super::{ActivityKind, CommandOutcome, OutputStyle, ReplActivity, ReplOutput, ReplRenderer};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PresentationMode {
    CompactAgentTurn,
    Detailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TurnCompletion {
    Succeeded,
    Failed,
    Cancelled,
}

pub(crate) struct HumanTurnPresenter<W> {
    renderer: ReplRenderer<W>,
    mode: PresentationMode,
    digest: Option<TurnDigest>,
}

impl<W: Write> HumanTurnPresenter<W> {
    pub(crate) fn new(writer: W, turn: u64, style: OutputStyle) -> Self {
        Self {
            renderer: ReplRenderer::new(writer, turn, style),
            mode: PresentationMode::Detailed,
            digest: None,
        }
    }

    pub(crate) fn begin_submission(&mut self, turn: u64, mode: PresentationMode) -> io::Result<()> {
        self.renderer.set_turn(turn)?;
        self.mode = mode;
        self.digest = match mode {
            PresentationMode::CompactAgentTurn => Some(TurnDigest::new()),
            PresentationMode::Detailed => None,
        };
        Ok(())
    }

    pub(crate) fn render(&mut self, output: &ReplOutput) -> io::Result<()> {
        match self.mode {
            PresentationMode::Detailed => self.renderer.render(output),
            PresentationMode::CompactAgentTurn => self.render_compact(output),
        }
    }

    pub(crate) fn finish_turn(&mut self, completion: TurnCompletion) -> io::Result<()> {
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
                let summary = digest.summary(completion, elapsed_millis);
                self.renderer.render(&ReplOutput::Status(summary))?;
                self.renderer.flush()
            }
        }
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.renderer.flush()
    }

    #[cfg(test)]
    fn into_inner(self) -> io::Result<W> {
        self.renderer.into_inner()
    }

    fn render_compact(&mut self, output: &ReplOutput) -> io::Result<()> {
        let Some(digest) = self.digest.as_mut() else {
            return self.renderer.render(output);
        };
        match output {
            ReplOutput::AssistantText(_text) | ReplOutput::AssistantDelta(_text) => {
                self.renderer.render(output)
            }
            ReplOutput::ShellCommand(command) => {
                digest.pending_command = Some(command.clone());
                self.renderer
                    .render_transient(&format!("◌ running · $ {command}"))
            }
            ReplOutput::CommandOutput(_output) => Ok(()),
            ReplOutput::CommandResult(result) => {
                digest.commands_run = digest.commands_run.saturating_add(1);
                let failed = match result.outcome {
                    CommandOutcome::Succeeded => false,
                    CommandOutcome::Failed
                    | CommandOutcome::TimedOut
                    | CommandOutcome::Signalled => true,
                };
                if !failed {
                    digest.pending_command = None;
                    return Ok(());
                }
                digest.commands_failed = digest.commands_failed.saturating_add(1);
                if let Some(command) = digest.pending_command.take() {
                    self.renderer.render(&ReplOutput::ShellCommand(command))?;
                }
                self.renderer.render(output)
            }
            ReplOutput::Activity(activity) => {
                digest.observe_activity_start(*activity);
                let activity = digest.render_activity(*activity);
                self.renderer.render_transient(&activity)
            }
            ReplOutput::ActivityFinished(activity) => {
                let activity = digest.render_activity(*activity);
                self.renderer.render_transient(&activity)
            }
            ReplOutput::FileEdited(path) => {
                digest.edited_files.insert(path.clone());
                self.renderer
                    .render_transient(&format!("◌ edited {}", path.display()))
            }
            ReplOutput::Status(status) => {
                digest.current_status = Some(status.clone());
                self.renderer.render_transient(&format!("◌ {status}"))
            }
            ReplOutput::Notice(_notice) => self.renderer.render(output),
            ReplOutput::Error(_error) => self.renderer.render(output),
        }
    }
}

struct TurnDigest {
    started: Instant,
    model_steps: usize,
    model_attempts: usize,
    commands_run: usize,
    commands_failed: usize,
    edited_files: BTreeSet<PathBuf>,
    pending_command: Option<String>,
    current_status: Option<String>,
}

impl TurnDigest {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            model_steps: 0,
            model_attempts: 0,
            commands_run: 0,
            commands_failed: 0,
            edited_files: BTreeSet::new(),
            pending_command: None,
            current_status: None,
        }
    }

    fn observe_activity_start(&mut self, activity: ReplActivity) {
        let ActivityKind::Thinking { attempt } = activity.kind else {
            return;
        };
        if activity.elapsed_millis != 0 {
            return;
        }
        self.model_attempts = self.model_attempts.saturating_add(1);
        if attempt == 1 {
            self.model_steps = self.model_steps.saturating_add(1);
        }
        self.current_status = None;
    }

    fn render_activity(&self, activity: ReplActivity) -> String {
        match activity.kind {
            ActivityKind::Thinking { attempt: 1 } => {
                let elapsed = activity_elapsed(activity.elapsed_millis);
                format!("◌ thinking · step {}{elapsed}", self.model_steps)
            }
            ActivityKind::Thinking { attempt } => {
                let elapsed = activity_elapsed(activity.elapsed_millis);
                format!("◌ thinking · attempt {attempt}{elapsed}")
            }
            ActivityKind::Running => {
                if let Some(command) = &self.pending_command {
                    let elapsed = activity_elapsed(activity.elapsed_millis);
                    return format!("◌ running · $ {command}{elapsed}");
                }
                if let Some(status) = &self.current_status {
                    let elapsed = activity_elapsed(activity.elapsed_millis);
                    return format!("◌ {status}{elapsed}");
                }
                let elapsed = activity_elapsed(activity.elapsed_millis);
                format!("◌ running{elapsed}")
            }
        }
    }

    fn summary(&self, completion: TurnCompletion, elapsed_millis: u64) -> String {
        let mut segments = Vec::new();
        if self.model_steps != 0 {
            segments.push(counted(self.model_steps, "step", "steps"));
        }
        if self.model_attempts > self.model_steps {
            segments.push(counted(self.model_attempts, "attempt", "attempts"));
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
            TurnCompletion::Succeeded => "✓ ",
            TurnCompletion::Failed => "✗ ",
            TurnCompletion::Cancelled => "○ cancelled after ",
        };
        format!("{marker}{}", segments.join(" · "))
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
    use crate::repl::{CommandResult, ReplOutput};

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
    fn compact_turn_keeps_the_answer_and_one_summary() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
        presenter
            .begin_submission(1, PresentationMode::CompactAgentTurn)
            .unwrap();
        let events = [
            ReplOutput::Activity(ReplActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 0,
            }),
            ReplOutput::Status(String::from("reading src/parser.rs")),
            ReplOutput::ShellCommand(String::from("cargo test parser")),
            ReplOutput::Activity(ReplActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 1_200,
            }),
            ReplOutput::CommandResult(command_result(CommandOutcome::Succeeded)),
            ReplOutput::FileEdited(PathBuf::from("src/parser.rs")),
            ReplOutput::AssistantDelta(String::from("Fixed it.")),
        ];
        for event in &events {
            presenter.render(event).unwrap();
        }
        presenter.finish_turn(TurnCompletion::Succeeded).unwrap();

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert!(output.contains("Fixed it."));
        assert!(output.contains("✓ 1 step · 1 file edited · 1 command passed"));
        let answer = output.find("Fixed it.").unwrap();
        let summary = output.find("✓ 1 step").unwrap();
        assert!(answer < summary);
        assert!(!output.contains("succeeded"));
        assert!(!output.contains("  > edited"));
    }

    #[test]
    fn compact_turn_keeps_failed_command_evidence() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
        presenter
            .begin_submission(1, PresentationMode::CompactAgentTurn)
            .unwrap();
        presenter
            .render(&ReplOutput::ShellCommand(String::from("cargo test")))
            .unwrap();
        presenter
            .render(&ReplOutput::CommandResult(command_result(
                CommandOutcome::Failed,
            )))
            .unwrap();
        presenter.finish_turn(TurnCompletion::Failed).unwrap();

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert!(output.contains("$ cargo test"));
        assert!(output.contains("failed · exit 1"));
        assert!(output.contains("✗ 1 command failed"));
    }

    #[test]
    fn detailed_submission_retains_the_complete_trace() {
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
        presenter
            .begin_submission(1, PresentationMode::Detailed)
            .unwrap();
        presenter
            .render(&ReplOutput::ShellCommand(String::from("cargo test")))
            .unwrap();
        presenter
            .render(&ReplOutput::CommandResult(command_result(
                CommandOutcome::Succeeded,
            )))
            .unwrap();
        presenter.finish_turn(TurnCompletion::Succeeded).unwrap();

        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert!(output.contains("$ cargo test"));
        assert!(output.contains("succeeded"));
        assert!(!output.contains("✓ "));
    }

    #[test]
    fn cancellation_summary_reports_where_the_turn_stopped() {
        let mut digest = TurnDigest::new();
        digest.model_steps = 4;
        digest.model_attempts = 4;

        assert_eq!(
            digest.summary(TurnCompletion::Cancelled, 11_000),
            "○ cancelled after 4 steps · 11s"
        );
    }
}
