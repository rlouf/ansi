//! How a tool call reads in the transcript, live and replayed.
//!
//! The REPL renders a tool call as it starts and returns; a replay renders
//! the journal events that recorded it. Both go through these functions,
//! so the two never disagree about what a call did, and the kind of a
//! call is decided once, from its canonical capability id.

use ansi_journal::Event;
use ansi_protocol::CapabilityId;
use serde_json::{Map, Value};

use super::{
    MODEL_CALL_EVENT, TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT, TOOL_STARTED_EVENT,
    TURN_FAILED_EVENT,
};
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

pub use ansi_protocol::{tool_finished, tool_started};
/// Returns the finished command a bash tool-result event describes.
pub fn command_finished(event: &Event) -> Option<CommandFinished> {
    if event.event_type != TOOL_COMPLETED_EVENT && event.event_type != TOOL_FAILED_EVENT {
        return None;
    }
    let capability_id = payload_capability_id(&event.payload);
    if !ansi_protocol::is_shell(capability_id.as_ref()) {
        return None;
    }
    ansi_protocol::command_from_result(event.payload.get("result")?.as_object()?)
}
