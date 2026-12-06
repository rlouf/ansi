//! Renders transient and retained tool calls identically.
use crate::{CapabilityId, Observation};
use ansi_interpreter::{
    ActionSummary, CommandFinished, CommandOutcome, CommandResult, CommandTermination,
    InterpreterEvent, compact_command_result,
};
use serde_json::{Map, Value};
use std::path::PathBuf;
/// Identifies the built-in shell independently of model-facing aliases.
pub fn is_shell(id: Option<&CapabilityId>) -> bool {
    tool_kind(id) == ToolKind::Shell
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

/// Renders an accepted tool call the way the REPL shows it live.
pub fn tool_started(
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
pub fn tool_finished(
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

/// Rebuilds a finished command from the bash tool's result object.
pub fn command_from_result(result: &Map<String, Value>) -> Option<CommandFinished> {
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
/// Turns a live observation into the events the REPL renders.
pub fn progress_events(observation: Observation) -> Vec<InterpreterEvent> {
    match observation {
        Observation::TextDelta { text } => vec![InterpreterEvent::AssistantDelta(text)],
        Observation::ReasoningDelta { text } if !text.is_empty() => {
            vec![InterpreterEvent::ReasoningDelta(text)]
        }
        Observation::ReasoningDelta { text: _ } => Vec::new(),
        Observation::Status { status: _, text } => vec![InterpreterEvent::Status(text)],
        Observation::ToolCallStarted {
            name,
            capability_id,
            input,
        } => vec![tool_started(capability_id.as_ref(), &name, &input)],
        Observation::ToolCallFinished {
            name,
            capability_id,
            status: _,
            result,
        } => tool_finished(capability_id.as_ref(), &name, &result),
    }
}
