//! Renders semantic actions, observations, commands, and context previews.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::provider::model::ConversationModel;
use crate::runtime::agent::{AgentEnvironment, CodingAgent, ModelInvocationPreview};
use crate::runtime::session::SessionEvent;
use crate::semantic::action::{Action, WriteTarget};
use crate::semantic::observation::{CommandFinished, Observation};
use crate::semantic::refs::FileRef;

use super::backend::ReplBackendError;
use super::log::ReplLogEntry;
use super::{CommandOutcome, CommandResult, ReplOutput};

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

pub(super) fn render_action(action: &Action, paths: &FilePaths) -> Option<ReplOutput> {
    match action {
        Action::Bash(action) => Some(ReplOutput::ShellCommand(action.command.clone())),
        Action::Read(action) => Some(ReplOutput::Status(format!(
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
            Some(ReplOutput::Status(format!("writing {path}")))
        }
        Action::Edit(action) => Some(ReplOutput::Status(format!(
            "editing {}",
            display_file(action.file, paths)
        ))),
        Action::Glob(action) => Some(ReplOutput::Status(format!(
            "finding files matching {}",
            action.pattern
        ))),
        Action::Search(action) => Some(ReplOutput::Status(format!(
            "searching for {}",
            action.pattern
        ))),
    }
}

pub(super) fn render_observation(
    observation: &Observation,
    paths: &FilePaths,
) -> Option<ReplOutput> {
    match observation {
        Observation::FileWritten(write) => Some(ReplOutput::FileEdited(PathBuf::from(
            display_file(write.file, paths),
        ))),
        Observation::EditApplied(edit) => Some(ReplOutput::FileEdited(PathBuf::from(
            display_file(edit.file, paths),
        ))),
        Observation::CommandFinished(command) => {
            Some(ReplOutput::CommandResult(compact_command_result(command)))
        }
        Observation::ActionRejected(rejected) => Some(ReplOutput::Error(rejected.message.clone())),
        Observation::StaleAction(stale) => Some(ReplOutput::Error(format!(
            "action is stale: expected {:?}, found {:?}",
            stale.expected_revision, stale.actual_revision
        ))),
        Observation::WorkspaceObserved(_workspace) => None,
        Observation::FileRead(_read) => None,
        Observation::FilesFound(_found) => None,
        Observation::SearchCompleted(_search) => None,
    }
}

pub(super) fn compact_command_result(command: &CommandFinished) -> CommandResult {
    let outcome = if command.timed_out {
        CommandOutcome::TimedOut
    } else {
        match command.exit_code {
            Some(0) => CommandOutcome::Succeeded,
            Some(_code) => CommandOutcome::Failed,
            None => CommandOutcome::Signalled,
        }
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
        exit_code: command.exit_code,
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

pub(super) fn format_command_status(command: &CommandFinished) -> String {
    compact_command_result(command).summary()
}

pub(super) fn session_command_observations(entry: &ReplLogEntry) -> Vec<&CommandFinished> {
    let mut commands = Vec::new();
    for event in &entry.agent_events {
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

pub(super) fn render_context(preview: &ModelInvocationPreview) -> Result<String, ReplBackendError> {
    let messages = serde_json::to_string_pretty(preview.messages())
        .map_err(|error| session_error(format!("could not render context messages: {error}")))?;
    let tools = serde_json::to_string_pretty(preview.tools())
        .map_err(|error| session_error(format!("could not render context tools: {error}")))?;
    Ok(format!(
        "next model request prefix (before the next user input)\n\nschema mode: {:?}\nestimated input tokens: ~{}\n\nsystem prompt:\n{}\n\nmessages:\n{}\n\ntool definitions:\n{}\n\naction domain:\n{:#?}",
        preview.schema_mode(),
        preview.estimated_input_tokens(),
        preview.system_prompt(),
        messages,
        tools,
        preview.action_domain(),
    ))
}

fn session_error(message: impl Into<String>) -> ReplBackendError {
    ReplBackendError::Session {
        message: message.into(),
    }
}
