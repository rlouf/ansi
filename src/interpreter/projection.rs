//! Renders semantic actions, observations, commands, and context previews.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::provider::model::ConversationModel;
use crate::runtime::agent::{AgentEnvironment, CodingAgent};
use crate::runtime::session::SessionEvent;
use crate::semantic::action::{Action, WriteTarget};
use crate::semantic::observation::{CommandFinished, CommandTermination, Observation};
use crate::semantic::refs::FileRef;

use crate::session::output::{CommandOutcome, CommandResult, RecordedOutput};
use crate::session::transcript::TranscriptEntry;

pub(super) type FilePaths = BTreeMap<FileRef, PathBuf>;

pub(super) fn known_paths<M, T>(agent: &CodingAgent<M, T>) -> FilePaths
where
    M: ConversationModel,
    T: AgentEnvironment,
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

pub(super) fn render_action(action: &Action, paths: &FilePaths) -> Option<RecordedOutput> {
    match action {
        Action::Bash(action) => Some(RecordedOutput::ShellCommand(action.command.clone())),
        Action::Read(action) => Some(RecordedOutput::Status(format!(
            "reading {}",
            display_file(action.file, paths)
        ))),
        Action::Write(action) => {
            let path = match &action.target {
                WriteTarget::Create { path } => path.display().to_string(),
                WriteTarget::Overwrite {
                    file,
                    base_revision: _base_revision,
                } => display_file(*file, paths),
            };
            Some(RecordedOutput::Status(format!("writing {path}")))
        }
        Action::Edit(action) => Some(RecordedOutput::Status(format!(
            "editing {}",
            display_file(action.file, paths)
        ))),
        Action::Glob(action) => Some(RecordedOutput::Status(format!(
            "finding files matching {}",
            action.pattern
        ))),
        Action::Search(action) => Some(RecordedOutput::Status(format!(
            "searching for {}",
            action.pattern
        ))),
    }
}

pub(super) fn render_observation(
    observation: &Observation,
    paths: &FilePaths,
) -> Option<RecordedOutput> {
    match observation {
        Observation::FileWritten(write) => Some(RecordedOutput::FileEdited(write.path.clone())),
        Observation::EditApplied(edit) => Some(RecordedOutput::FileEdited(PathBuf::from(
            display_file(edit.file, paths),
        ))),
        Observation::CommandFinished(command) => Some(RecordedOutput::CommandResult(
            compact_command_result(command),
        )),
        Observation::ActionRejected(rejected) => {
            Some(RecordedOutput::Error(rejected.message.clone()))
        }
        Observation::StaleAction(stale) => Some(RecordedOutput::Error(format!(
            "action is stale: expected {:?}, found {:?}",
            stale.expected_revision, stale.actual_revision
        ))),
        Observation::WorkspaceObserved(_workspace) => None,
        Observation::FileRead(_read) => None,
        Observation::FilesFound(_found) => None,
        Observation::SearchCompleted(_search) => None,
    }
}

pub(crate) fn compact_command_result(command: &CommandFinished) -> CommandResult {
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

pub(super) fn command_output_lines(output: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for line in output.lines() {
        lines.push(line.to_owned());
    }
    lines
}

pub(super) fn has_meaningful_line(lines: &[String]) -> bool {
    for line in lines {
        if !line.trim().is_empty() {
            return true;
        }
    }
    false
}

pub(super) fn last_meaningful_line(lines: &[String]) -> Option<String> {
    for line in lines.iter().rev() {
        if !line.trim().is_empty() {
            return Some(line.clone());
        }
    }
    None
}

pub(super) fn trailing_meaningful_lines(lines: &[String], limit: usize) -> Vec<String> {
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

pub(crate) fn session_command_observations(entry: &TranscriptEntry) -> Vec<&CommandFinished> {
    command_observations(&entry.agent_events)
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
