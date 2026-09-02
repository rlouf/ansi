//! Turns semantic actions and observations into durable recorded output.
//!
//! The wording of every line lives with the renderers; this module only
//! decides which observation becomes which [`RecordedOutput`] and when.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::provider::model::ConversationModel;
use crate::runtime::agent::CodingAgent;
use crate::runtime::journal::SessionEvent;
use crate::semantic::action::{Action, WriteTarget};
use crate::semantic::observation::{CommandFinished, CommandTermination, Observation};
use crate::semantic::refs::FileRef;
use crate::transcript::output::{ActionSummary, CommandOutcome, CommandResult, RecordedOutput};

pub(super) type FilePaths = BTreeMap<FileRef, PathBuf>;

/// Says how one observation reaches the transcript.
pub(super) enum ObservationOutput {
    /// The action was refused; the running activity fails with this message.
    Rejected(String),
    /// A file changed; it renders after the step, once every path is known.
    Deferred,
    /// The observation renders immediately.
    Recorded(RecordedOutput),
    /// The observation only feeds agent knowledge.
    Silent,
}

pub(super) fn known_paths<M>(agent: &CodingAgent<M>) -> FilePaths
where
    M: ConversationModel,
{
    let mut paths = BTreeMap::new();
    for known in agent.knowledge().files().values() {
        paths.insert(known.reference(), known.path().to_path_buf());
    }
    paths
}

pub(super) fn display_file(file: FileRef, paths: &FilePaths) -> String {
    let Some(path) = paths.get(&file) else {
        return file.to_string();
    };
    path.display().to_string()
}

pub(super) fn render_action(action: &Action, paths: &FilePaths) -> RecordedOutput {
    let summary = match action {
        Action::Bash(action) => return RecordedOutput::ShellCommand(action.command.clone()),
        Action::Read(action) => ActionSummary::Read {
            path: display_file(action.file, paths),
        },
        Action::Write(action) => ActionSummary::Write {
            path: match &action.target {
                WriteTarget::Create { path } => path.display().to_string(),
                WriteTarget::Overwrite {
                    file,
                    base_revision: _base_revision,
                } => display_file(*file, paths),
            },
        },
        Action::Edit(action) => ActionSummary::Edit {
            path: display_file(action.file, paths),
        },
        Action::Glob(action) => ActionSummary::Glob {
            pattern: action.pattern.clone(),
        },
        Action::Search(action) => ActionSummary::Search {
            pattern: action.pattern.clone(),
        },
    };
    RecordedOutput::ActionStarted(summary)
}

pub(super) fn observe(observation: &Observation) -> ObservationOutput {
    match observation {
        Observation::FileWritten(_) | Observation::EditApplied(_) => ObservationOutput::Deferred,
        Observation::CommandFinished(command) => ObservationOutput::Recorded(
            RecordedOutput::CommandResult(compact_command_result(command)),
        ),
        Observation::ActionRejected(rejected) => {
            ObservationOutput::Rejected(rejected.message.clone())
        }
        Observation::WorkspaceObserved(_)
        | Observation::FileRead(_)
        | Observation::FilesFound(_)
        | Observation::SearchCompleted(_) => ObservationOutput::Silent,
    }
}

/// Renders a file change deferred by [`observe`] now that every path is known.
pub(super) fn deferred_output(
    observation: &Observation,
    paths: &FilePaths,
) -> Option<RecordedOutput> {
    match observation {
        Observation::FileWritten(write) => Some(RecordedOutput::FileEdited(write.path.clone())),
        Observation::EditApplied(edit) => Some(RecordedOutput::FileEdited(PathBuf::from(
            display_file(edit.file, paths),
        ))),
        Observation::CommandFinished(_)
        | Observation::ActionRejected(_)
        | Observation::WorkspaceObserved(_)
        | Observation::FileRead(_)
        | Observation::FilesFound(_)
        | Observation::SearchCompleted(_) => None,
    }
}

/// Condenses one finished command into the compact result shown in transcripts.
///
/// Successful commands keep at most their last meaningful line; failures keep
/// the trailing lines of whichever stream explains them.
///
/// # Examples
///
/// ```
/// use ansi::interpreter::{CommandFinished, CommandOutcome, compact_command_result};
/// use ansi::semantic::observation::CommandTermination;
///
/// let command = CommandFinished {
///     command: "true".into(),
///     termination: CommandTermination::Exited { code: 0 },
///     stdout: String::new(),
///     stderr: String::new(),
///     stdout_truncated: false,
///     stderr_truncated: false,
///     duration_millis: 3,
/// };
/// assert_eq!(compact_command_result(&command).outcome, CommandOutcome::Succeeded);
/// ```
#[must_use]
pub fn compact_command_result(command: &CommandFinished) -> CommandResult {
    let (outcome, exit_code) = match command.termination {
        CommandTermination::Exited { code: 0 } => (CommandOutcome::Succeeded, Some(0)),
        CommandTermination::Exited { code } => (CommandOutcome::Failed, Some(code)),
        CommandTermination::Signaled { signal: _signal } => (CommandOutcome::Signalled, None),
        CommandTermination::TimedOut => (CommandOutcome::TimedOut, None),
    };
    let stdout = command_output_lines(&command.stdout);
    let stderr = command_output_lines(&command.stderr);
    let captured_lines = stdout.len().saturating_add(stderr.len());
    let excerpt = if captured_lines <= 3 {
        let mut excerpt = stdout;
        excerpt.extend(stderr);
        excerpt
    } else {
        match outcome {
            CommandOutcome::Succeeded => {
                let line = match last_meaningful_line(&stdout) {
                    Some(line) => Some(line),
                    None => last_meaningful_line(&stderr),
                };
                match line {
                    Some(line) => vec![line],
                    None => Vec::new(),
                }
            }
            CommandOutcome::Failed | CommandOutcome::TimedOut | CommandOutcome::Signalled => {
                let source = if has_meaningful_line(&stderr) {
                    &stderr
                } else {
                    &stdout
                };
                trailing_meaningful_lines(source, 5)
            }
        }
    };
    CommandResult {
        outcome,
        exit_code,
        duration_millis: command.duration_millis,
        captured_lines,
        capture_truncated: command.stdout_truncated || command.stderr_truncated,
        excerpt,
    }
}

fn command_output_lines(output: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for line in output.lines() {
        lines.push(line.to_owned());
    }
    lines
}

fn has_meaningful_line(lines: &[String]) -> bool {
    for line in lines {
        if !line.trim().is_empty() {
            return true;
        }
    }
    false
}

fn last_meaningful_line(lines: &[String]) -> Option<String> {
    for line in lines.iter().rev() {
        if !line.trim().is_empty() {
            return Some(line.clone());
        }
    }
    None
}

fn trailing_meaningful_lines(lines: &[String], limit: usize) -> Vec<String> {
    let mut excerpt = Vec::new();
    for line in lines.iter().rev() {
        if line.trim().is_empty() {
            continue;
        }
        excerpt.push(line.clone());
        if excerpt.len() == limit {
            break;
        }
    }
    excerpt.reverse();
    excerpt
}

pub(super) fn command_observations(events: &[SessionEvent]) -> Vec<&CommandFinished> {
    let mut commands = Vec::new();
    for event in events {
        let SessionEvent::KnowledgeObserved(observation) = event else {
            continue;
        };
        let Observation::CommandFinished(command) = observation else {
            continue;
        };
        commands.push(command);
    }
    commands
}
