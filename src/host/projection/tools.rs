//! How a tool call reads in the transcript, live and replayed.
//!
//! The REPL renders a tool call as it starts and returns; a replay renders
//! the journal events that recorded it. Both go through these functions,
//! so the two never disagree about what a call did, and the kind of a
//! call is decided once, from its canonical capability id.

use std::path::PathBuf;

use ansi_agent::CapabilityId;
use ansi_journal::Event;
use serde_json::{Map, Value};

use super::{
    MODEL_CALL_EVENT, TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT, TOOL_STARTED_EVENT,
    TURN_FAILED_EVENT,
};
use crate::interpreter::{
    ActionSummary, CommandFinished, CommandOutcome, CommandResult, CommandTermination,
    InterpreterEvent, RecordedOutput, compact_command_result,
};

/// Projects one journal event into the durable output a turn replay shows.
pub(crate) fn recorded_output(event: &Event) -> Vec<RecordedOutput> {
    let payload = &event.payload;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let capability_id = payload_capability_id(payload);
    if event.event_type == MODEL_CALL_EVENT {
        let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
        if content.is_empty() {
            return Vec::new();
        }
        return vec![RecordedOutput::AssistantText(content.to_owned())];
    }
    if event.event_type == TOOL_STARTED_EVENT {
        let input = payload
            .get("input")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        return match tool_started(capability_id.as_ref(), name, &input) {
            InterpreterEvent::ShellCommand(command) => vec![RecordedOutput::ShellCommand(command)],
            InterpreterEvent::ActionStarted(summary) => {
                vec![RecordedOutput::ActionStarted(summary)]
            }
            _other => Vec::new(),
        };
    }
    if event.event_type == TOOL_COMPLETED_EVENT || event.event_type == TOOL_FAILED_EVENT {
        let result = payload
            .get("result")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut output = Vec::new();
        for finished in tool_finished(capability_id.as_ref(), name, &result) {
            match finished {
                InterpreterEvent::CommandResult(result) => {
                    output.push(RecordedOutput::CommandResult(result));
                }
                InterpreterEvent::FileEdited(path) => output.push(RecordedOutput::FileEdited(path)),
                InterpreterEvent::Error(error) => output.push(RecordedOutput::Error(error)),
                _other => {}
            }
        }
        return output;
    }
    if event.event_type == TURN_FAILED_EVENT {
        let reason = payload
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("aborted");
        return vec![RecordedOutput::Error(format!("turn aborted: {reason}"))];
    }
    Vec::new()
}

/// Says what a tool call does to the workspace, decided once from the
/// canonical capability id so that neither a model-facing alias nor a
/// profile rename reaches the transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolKind {
    Shell,
    Read,
    Write,
    Edit,
    List,
    Search,
    Other,
}

fn tool_kind(capability_id: Option<&CapabilityId>) -> ToolKind {
    let Some(capability_id) = capability_id else {
        return ToolKind::Other;
    };
    match capability_id.as_str() {
        "ansi.bash" => ToolKind::Shell,
        "ansi.read" => ToolKind::Read,
        "ansi.write" => ToolKind::Write,
        "ansi.edit" | "ansi.patch" => ToolKind::Edit,
        "ansi.ls" => ToolKind::List,
        "ansi.grep" | "ansi.ast_grep" => ToolKind::Search,
        _other => ToolKind::Other,
    }
}

/// Reads the canonical capability id a tool event carries, if the call
/// resolved to one.
fn payload_capability_id(payload: &Map<String, Value>) -> Option<CapabilityId> {
    payload
        .get("capability_id")
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
}

/// Renders an accepted tool call the way the REPL shows it live.
pub(crate) fn tool_started(
    capability_id: Option<&CapabilityId>,
    name: &str,
    input: &Map<String, Value>,
) -> InterpreterEvent {
    let text = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match tool_kind(capability_id) {
        ToolKind::Shell => InterpreterEvent::ShellCommand(text("command")),
        ToolKind::Read => {
            InterpreterEvent::ActionStarted(ActionSummary::Read { path: text("path") })
        }
        ToolKind::Write => {
            InterpreterEvent::ActionStarted(ActionSummary::Write { path: text("path") })
        }
        ToolKind::Edit => {
            InterpreterEvent::ActionStarted(ActionSummary::Edit { path: text("path") })
        }
        ToolKind::List => InterpreterEvent::ActionStarted(ActionSummary::Glob {
            pattern: text("path"),
        }),
        ToolKind::Search => InterpreterEvent::ActionStarted(ActionSummary::Search {
            pattern: text("pattern"),
        }),
        ToolKind::Other => InterpreterEvent::ActionStarted(ActionSummary::Capability {
            tool: name.to_owned(),
        }),
    }
}

/// Renders a returned tool call the way the REPL shows it live.
pub(crate) fn tool_finished(
    capability_id: Option<&CapabilityId>,
    name: &str,
    result: &Map<String, Value>,
) -> Vec<InterpreterEvent> {
    let ok = result.get("ok") == Some(&Value::Bool(true));
    let kind = tool_kind(capability_id);
    if kind == ToolKind::Shell {
        let Some(finished) = command_from_result(result) else {
            let message = result
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("shell returned no command result");
            return vec![
                InterpreterEvent::CommandResult(CommandResult {
                    outcome: CommandOutcome::Failed,
                    exit_code: None,
                    duration_millis: 0,
                    captured_lines: 0,
                    capture_truncated: false,
                    excerpt: Vec::new(),
                }),
                InterpreterEvent::Error(format!("{name}: {message}")),
            ];
        };
        return vec![InterpreterEvent::CommandResult(compact_command_result(
            &finished,
        ))];
    }
    if !ok {
        let message = result
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("failed");
        return vec![InterpreterEvent::Error(format!("{name}: {message}"))];
    }
    match kind {
        ToolKind::Write | ToolKind::Edit => {
            let path = result
                .get("metadata")
                .and_then(|metadata| metadata.get("path"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if path.is_empty() {
                return Vec::new();
            }
            vec![InterpreterEvent::FileEdited(PathBuf::from(path))]
        }
        ToolKind::Shell | ToolKind::Read | ToolKind::List | ToolKind::Search | ToolKind::Other => {
            Vec::new()
        }
    }
}

/// Returns the finished command a bash tool-result event describes.
pub(crate) fn command_finished(event: &Event) -> Option<CommandFinished> {
    if event.event_type != TOOL_COMPLETED_EVENT && event.event_type != TOOL_FAILED_EVENT {
        return None;
    }
    let capability_id = payload_capability_id(&event.payload);
    if tool_kind(capability_id.as_ref()) != ToolKind::Shell {
        return None;
    }
    command_from_result(event.payload.get("result")?.as_object()?)
}

/// Rebuilds a finished command from the bash tool's result object.
fn command_from_result(result: &Map<String, Value>) -> Option<CommandFinished> {
    let metadata = result.get("metadata")?.as_object()?;
    let command = metadata.get("command")?.as_str()?.to_owned();
    let status = metadata.get("status").and_then(Value::as_i64).unwrap_or(-1);
    let timed_out = metadata.get("timed_out").and_then(Value::as_bool) == Some(true);
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
        .and_then(|first| first.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let termination = if timed_out {
        CommandTermination::TimedOut
    } else {
        CommandTermination::Exited {
            code: i32::try_from(status).unwrap_or(-1),
        }
    };
    Some(CommandFinished {
        command,
        termination,
        duration_millis: metadata
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        stdout: text,
        stdout_truncated: metadata
            .get("stdout_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        stderr: String::new(),
        stderr_truncated: metadata
            .get("stderr_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}
