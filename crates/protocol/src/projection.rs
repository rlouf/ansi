//! How a tool call reads in the transcript, live and replayed.
//!
//! The REPL renders a tool call as it starts and returns; a replay renders
//! the journal events that recorded it. Both go through these functions,
//! so the two never disagree about what a call did, and the kind of a
//! call is decided once, from its canonical capability id.

use crate::CapabilityId;
use crate::Event;
use serde_json::{Map, Value};

use crate::event_types;
/// The agent runner's model-call event.
pub const MODEL_CALL_EVENT: &str = event_types::MODEL_CALL_COMPLETED;
/// The agent runner's accepted-tool-call event.
pub const TOOL_STARTED_EVENT: &str = event_types::TOOL_CALL_STARTED;
/// The agent runner's successful tool-result event.
pub const TOOL_COMPLETED_EVENT: &str = event_types::TOOL_CALL_COMPLETED;
/// The agent runner's failed tool-result event.
pub const TOOL_FAILED_EVENT: &str = event_types::TOOL_CALL_FAILED;
/// The agent runner's aborted-turn event.
pub const TURN_FAILED_EVENT: &str = event_types::TURN_FAILED;

use ansi_interpreter::{CommandFinished, InterpreterEvent, RecordedOutput};
/// Projects one journal event into the durable output a turn replay shows.
pub fn recorded_output(event: &Event) -> Vec<RecordedOutput> {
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

/// Reads the canonical capability id a tool event carries, if the call
/// resolved to one.
fn payload_capability_id(payload: &Map<String, Value>) -> Option<CapabilityId> {
    payload
        .get("capability_id")
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
}

use crate::{tool_finished, tool_started};
/// Returns the finished command a bash tool-result event describes.
pub fn command_finished(event: &Event) -> Option<CommandFinished> {
    if event.event_type != TOOL_COMPLETED_EVENT && event.event_type != TOOL_FAILED_EVENT {
        return None;
    }
    let capability_id = payload_capability_id(&event.payload);
    if !crate::is_shell(capability_id.as_ref()) {
        return None;
    }
    crate::command_from_result(event.payload.get("result")?.as_object()?)
}

use crate::MODEL_CALL_LIMIT;
/// Publishes only the final text committed by a normally finished model run.
pub fn completed_answer(events: &[Event]) -> Result<Option<&str>, &'static str> {
    let mut terminal = None;
    for event in events {
        match event.event_type.as_str() {
            crate::dispatch_types::ATTEMPT_COMPLETED
            | crate::dispatch_types::ATTEMPT_FAILED
            | crate::dispatch_types::ATTEMPT_CANCELLED => terminal = Some(event),
            _other => {}
        }
    }
    let Some(terminal) = terminal else {
        return Ok(None);
    };
    if terminal.event_type != crate::dispatch_types::ATTEMPT_COMPLETED {
        return Ok(None);
    }
    let result = terminal
        .payload
        .get("result")
        .ok_or("The completed run has no retained result.")?;
    match result.get("stop_reason").and_then(Value::as_str) {
        Some("finished") => {}
        Some("max_model_calls") => return Err(MODEL_CALL_LIMIT),
        _reason => return Err("The run stopped before a final answer was completed."),
    }
    let answer = result
        .get("final_answer")
        .and_then(Value::as_str)
        .ok_or("The completed run has no retained final answer.")?;
    if answer.len() > 1024 * 1024 {
        return Err("The final answer exceeds the 1 MiB output limit.");
    }
    Ok(Some(answer))
}

/// Projects one run into the transcript shown by local and remote clients.
pub fn turn_output(events: &[Event], shell: bool) -> Vec<RecordedOutput> {
    let mut output = Vec::new();
    let mut pending = Vec::new();
    for event in events {
        if shell && event.event_type == MODEL_CALL_EVENT {
            pending.extend(recorded_output(event));
            continue;
        }
        if shell && event.event_type == TOOL_STARTED_EVENT {
            output.append(&mut pending);
        }
        output.extend(recorded_output(event));
        if shell {
            match event.event_type.as_str() {
                crate::dispatch_types::ATTEMPT_FAILED => output.push(RecordedOutput::Error(
                    event
                        .payload
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("The run failed.")
                        .to_owned(),
                )),
                crate::dispatch_types::ATTEMPT_CANCELLED => {
                    output.push(RecordedOutput::Notice("The run was cancelled.".to_owned()))
                }
                _other => {}
            }
        }
    }
    if shell {
        match completed_answer(events) {
            Ok(Some(answer)) if !answer.is_empty() => {
                output.push(RecordedOutput::AssistantText(answer.to_owned()))
            }
            Ok(_answer) => {}
            Err(error) => output.push(RecordedOutput::Error(error.to_owned())),
        }
    }
    output
}
