//! The `ansi.runtime_event.v1` encoding of events for `--jsonl` consumers.

use serde_json::{Value, json};

use super::{ActivityKind, CommandOutcome, InterpreterActivity, InterpreterEvent};

/// The schema every `--jsonl` line declares.
pub const RUNTIME_EVENT_SCHEMA: &str = "ansi.runtime_event.v1";

/// Encodes one event as a tagged object under a `kind` key.
pub fn runtime_event_value(event: &InterpreterEvent) -> Value {
    match event {
        InterpreterEvent::TurnStarted { turn, input } => {
            json!({"kind": "turn_started", "turn": turn, "input": input})
        }
        InterpreterEvent::ActionFinished(summary) => {
            json!({"kind": "action_finished", "action": summary})
        }
        InterpreterEvent::TurnUsage(usage) => json!({
            "kind": "turn_usage",
            "usage": usage,
        }),
        InterpreterEvent::TurnFinished {
            turn,
            outcome,
            steps,
            elapsed_millis,
        } => json!({
            "kind": "turn_finished",
            "turn": turn,
            "outcome": outcome,
            "steps": steps,
            "elapsed_millis": elapsed_millis,
        }),
        InterpreterEvent::AssistantText(text) => json!({"kind": "assistant_text", "text": text}),
        InterpreterEvent::AssistantDelta(text) => json!({"kind": "assistant_delta", "text": text}),
        InterpreterEvent::ReasoningDelta(text) => json!({"kind": "reasoning_delta", "text": text}),
        InterpreterEvent::ShellCommand(command) => {
            json!({"kind": "shell_command", "command": command})
        }
        InterpreterEvent::CommandResult(result) => json!({
            "kind": "command_result",
            "outcome": command_outcome_name(result.outcome),
            "exit_code": result.exit_code,
            "duration_millis": result.duration_millis,
            "captured_lines": result.captured_lines,
            "capture_truncated": result.capture_truncated,
            "excerpt": result.excerpt,
        }),
        InterpreterEvent::Activity(activity) => activity_value("activity", activity),
        InterpreterEvent::Subagents(activity) => json!({"kind": "subagents", "counts": activity}),
        InterpreterEvent::ActivityFinished(activity) => {
            activity_value("activity_finished", activity)
        }
        InterpreterEvent::FileEdited(path) => json!({"kind": "file_edited", "path": path}),
        InterpreterEvent::ActionStarted(summary) => {
            json!({"kind": "action_started", "action": summary})
        }
        InterpreterEvent::Status(status) => json!({"kind": "status", "message": status}),
        InterpreterEvent::Inspection(inspection) => {
            json!({"kind": "inspection", "inspection": inspection})
        }
        InterpreterEvent::Notice(notice) => json!({"kind": "notice", "message": notice}),
        InterpreterEvent::Error(error) => json!({"kind": "error", "message": error}),
    }
}

fn activity_value(kind: &str, activity: &InterpreterActivity) -> Value {
    let (activity_kind, attempt) = match activity.kind {
        ActivityKind::Thinking { attempt } => ("thinking", Some(attempt)),
        ActivityKind::Running => ("running", None),
    };
    json!({
        "kind": kind,
        "activity": activity_kind,
        "attempt": attempt,
        "elapsed_millis": activity.elapsed_millis,
    })
}

const fn command_outcome_name(outcome: CommandOutcome) -> &'static str {
    match outcome {
        CommandOutcome::Succeeded => "succeeded",
        CommandOutcome::Failed => "failed",
        CommandOutcome::TimedOut => "timed_out",
        CommandOutcome::Signalled => "signalled",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::runtime_event_value;
    use crate::{ActionSummary, InterpreterEvent, TurnOutcome};

    #[test]
    fn turn_and_action_boundaries_have_stable_json_kinds() {
        assert_eq!(
            runtime_event_value(&InterpreterEvent::TurnStarted {
                turn: 3,
                input: String::from("!!cargo test"),
            }),
            json!({"kind": "turn_started", "turn": 3, "input": "!!cargo test"})
        );
        assert_eq!(
            runtime_event_value(&InterpreterEvent::ActionFinished(ActionSummary::Read {
                path: String::from("src/main.rs"),
            })),
            json!({"kind": "action_finished", "action": {"kind": "read", "path": "src/main.rs"}})
        );
        assert_eq!(
            runtime_event_value(&InterpreterEvent::TurnFinished {
                turn: 3,
                outcome: TurnOutcome::Cancelled,
                steps: 2,
                elapsed_millis: 40,
            }),
            json!({
                "kind": "turn_finished",
                "turn": 3,
                "outcome": "cancelled",
                "steps": 2,
                "elapsed_millis": 40,
            })
        );
    }
}
