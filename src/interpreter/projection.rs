//! Renders semantic actions, observations, commands, and context previews.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::provider::model::ConversationModel;
use crate::runtime::agent::{AgentEnvironment, CodingAgent, ModelInvocationPreview};
use crate::runtime::session::SessionEvent;
use crate::runtime::trajectory::ModelInvocation;
use crate::semantic::action::{Action, WriteTarget};
use crate::semantic::observation::{CommandFinished, Observation};
use crate::semantic::refs::FileRef;

use super::driver::InterpreterError;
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
        Observation::FileWritten(write) => Some(RecordedOutput::FileEdited(PathBuf::from(
            display_file(write.file, paths),
        ))),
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

pub(crate) fn format_command_status(command: &CommandFinished) -> String {
    compact_command_result(command).summary()
}

pub(crate) fn session_command_observations(entry: &TranscriptEntry) -> Vec<&CommandFinished> {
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

pub(super) fn render_context(preview: &ModelInvocationPreview) -> Result<String, InterpreterError> {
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

pub(crate) fn render_request(invocation: &ModelInvocation) -> Result<String, InterpreterError> {
    let messages = serde_json::to_string_pretty(invocation.request.conversation().messages())
        .map_err(|error| session_error(format!("could not render request messages: {error}")))?;
    let tools = serde_json::to_string_pretty(invocation.request.tools())
        .map_err(|error| session_error(format!("could not render request tools: {error}")))?;
    let options = serde_json::to_string_pretty(invocation.request.metadata().options())
        .map_err(|error| session_error(format!("could not render request options: {error}")))?;
    let payload = serde_json::to_string_pretty(invocation.request.payload())
        .map_err(|error| session_error(format!("could not render provider payload: {error}")))?;
    Ok(format!(
        "model request\n\ninvocation: {}\nturn: {}\nattempt: {}\nprovider: {}\nmodel: {}\nmode: {:?}\nschema mode: {:?}\npayload hash: {}\n\nsystem prompt:\n{}\n\nmessages:\n{}\n\ntool definitions:\n{}\n\nprovider options:\n{}\n\nexact provider payload:\n{}\n\naction domain:\n{:#?}",
        invocation.id().as_str(),
        invocation.turn,
        invocation.attempt,
        invocation.request.metadata().provider(),
        invocation.request.metadata().model(),
        invocation.request.mode(),
        invocation.schema_mode,
        invocation.request.payload_hash(),
        invocation.request.system_prompt(),
        messages,
        tools,
        options,
        payload,
        invocation.action_domain,
    ))
}

pub(super) fn render_request_diff(
    before: &ModelInvocation,
    after: &ModelInvocation,
) -> Result<String, InterpreterError> {
    let mut rendered = format!(
        "model request diff: turn {} -> turn {}\n\n{}\n{}\n",
        before.turn,
        after.turn,
        request_component_change(
            "system prompt",
            before.request.system_prompt(),
            after.request.system_prompt(),
        ),
        request_component_change(
            "conversation",
            &serde_json::to_string_pretty(before.request.conversation()).map_err(|error| {
                session_error(format!("could not render earlier conversation: {error}"))
            })?,
            &serde_json::to_string_pretty(after.request.conversation()).map_err(|error| {
                session_error(format!("could not render later conversation: {error}"))
            })?,
        ),
    );
    rendered.push_str(&request_component_change(
        "tool definitions",
        &serde_json::to_string_pretty(before.request.tools())
            .map_err(|error| session_error(format!("could not render earlier tools: {error}")))?,
        &serde_json::to_string_pretty(after.request.tools())
            .map_err(|error| session_error(format!("could not render later tools: {error}")))?,
    ));
    rendered.push('\n');
    rendered.push_str(&request_component_change(
        "provider options",
        &serde_json::to_string_pretty(before.request.metadata().options())
            .map_err(|error| session_error(format!("could not render earlier options: {error}")))?,
        &serde_json::to_string_pretty(after.request.metadata().options())
            .map_err(|error| session_error(format!("could not render later options: {error}")))?,
    ));
    rendered.push('\n');
    rendered.push_str(&request_component_change(
        "provider payload",
        &serde_json::to_string_pretty(before.request.payload())
            .map_err(|error| session_error(format!("could not render earlier payload: {error}")))?,
        &serde_json::to_string_pretty(after.request.payload())
            .map_err(|error| session_error(format!("could not render later payload: {error}")))?,
    ));
    Ok(rendered)
}

fn request_component_change(name: &str, before: &str, after: &str) -> String {
    if before == after {
        return format!("{name}: unchanged");
    }
    format!("{name}: changed\n\n--- before\n{before}\n\n+++ after\n{after}")
}

fn session_error(message: impl Into<String>) -> InterpreterError {
    crate::session::SessionError::new(message).into()
}
