//! Converts a successful agent run into a typed Dispatch attempt completion.

use std::fmt;

use ansi_agent::{AgentProposal, AgentRunResult, RunStopReason};
use ansi_dispatch::{AttemptCompletion, AttemptCompletionDisposition, AttemptControl};
use serde_json::{Map, Value};

/// Classifies a failure while handing an agent result to Dispatch.
///
/// # Examples
///
/// ```
/// let kind = ansi_host::CompletionHandoffErrorKind::MalformedUsage;
/// assert_eq!(kind.reason(), "malformed_usage");
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompletionHandoffErrorKind {
    /// A platform-sized request position does not fit Dispatch's durable type.
    ControlPositionOverflow,
    /// Agent telemetry carries a non-object usage value.
    MalformedUsage,
}

impl CompletionHandoffErrorKind {
    /// Returns a stable machine-readable reason.
    pub fn reason(self) -> &'static str {
        match self {
            CompletionHandoffErrorKind::ControlPositionOverflow => "control_position_overflow",
            CompletionHandoffErrorKind::MalformedUsage => "malformed_usage",
        }
    }
}

/// Reports why an agent result cannot become a Dispatch completion.
///
/// # Examples
///
/// ```
/// # fn inspect(error: &ansi_host::CompletionHandoffError) {
/// assert!(!error.detail().is_empty());
/// let _kind = error.kind();
/// # }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionHandoffError {
    kind: CompletionHandoffErrorKind,
    detail: String,
}

impl CompletionHandoffError {
    fn new(kind: CompletionHandoffErrorKind, detail: impl Into<String>) -> Self {
        CompletionHandoffError {
            kind,
            detail: detail.into(),
        }
    }

    /// Returns the stable failure class.
    pub fn kind(&self) -> CompletionHandoffErrorKind {
        self.kind
    }

    /// Returns the stable machine-readable reason.
    pub fn reason(&self) -> &'static str {
        self.kind.reason()
    }

    /// Returns the human-readable failure detail.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for CompletionHandoffError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.reason(), self.detail)
    }
}

impl std::error::Error for CompletionHandoffError {}

/// Converts one successful agent result into a typed Dispatch completion.
///
/// # Examples
///
/// ```
/// let result = ansi_agent::AgentRunResult {
///     final_answer: "done".to_owned(),
///     ..ansi_agent::AgentRunResult::default()
/// };
/// let completion = ansi_host::attempt_completion("2026-08-12T10:00:01Z", &result)?;
/// assert_eq!(completion.metadata()["final_answer"], "done");
/// # Ok::<(), ansi_host::CompletionHandoffError>(())
/// ```
///
/// # Errors
///
/// Returns [`CompletionHandoffError`] when usage telemetry is not an object, a
/// control position does not fit Dispatch's durable `u64`, or the result
/// contains a content-promotion proposal that Dispatch cannot commit atomically.
pub fn attempt_completion(
    finished_at: impl Into<String>,
    result: &AgentRunResult,
) -> Result<AttemptCompletion, CompletionHandoffError> {
    let mut metadata = Map::new();
    metadata.insert(
        "final_answer".to_owned(),
        Value::String(result.final_answer.clone()),
    );
    if let Some(final_object_id) = &result.final_object_id {
        metadata.insert(
            "final_object_id".to_owned(),
            Value::String(final_object_id.clone()),
        );
    }
    if let Some(stop_reason) = result.stop_reason {
        let stop_reason = match stop_reason {
            RunStopReason::Finished => "finished",
            RunStopReason::ToolStop => "tool_stop",
            RunStopReason::MaxModelCalls => "max_model_calls",
        };
        metadata.insert(
            "stop_reason".to_owned(),
            Value::String(stop_reason.to_owned()),
        );
    }
    if let Some(usage) = result.telemetry.get("usage") {
        let Value::Object(usage) = usage else {
            return Err(CompletionHandoffError::new(
                CompletionHandoffErrorKind::MalformedUsage,
                "telemetry.usage must be a JSON object",
            ));
        };
        metadata.insert("usage".to_owned(), Value::Object(usage.clone()));
    }
    if let Some(window) = result
        .telemetry
        .get("model_context_tokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0)
    {
        metadata.insert("context_window_tokens".to_owned(), Value::from(window));
    }

    let mut controls = Vec::new();
    for proposal in &result.proposals {
        match proposal {
            AgentProposal::Publish {
                handle,
                event_type,
                payload,
                at,
                position,
            } => {
                let position = completion_position(*position)?;
                controls.push(AttemptControl::publish(
                    handle,
                    event_type,
                    payload.clone(),
                    at.clone(),
                    position,
                ));
            }
            AgentProposal::Wait {
                handle,
                event_type,
                fields,
                deadline,
                position,
            } => {
                let position = completion_position(*position)?;
                controls.push(AttemptControl::wait(
                    handle,
                    event_type,
                    fields.clone(),
                    deadline.clone(),
                    position,
                ));
            }
            AgentProposal::Cancel {
                handle,
                reason,
                source_agent_id,
                source_session_id,
                position,
            } => {
                let position = completion_position(*position)?;
                controls.push(AttemptControl::cancel(
                    handle,
                    reason.clone(),
                    source_agent_id,
                    source_session_id,
                    position,
                ));
            }
        }
    }

    Ok(AttemptCompletion::new(
        finished_at,
        AttemptCompletionDisposition::Succeeded,
        metadata,
        controls,
    ))
}

fn completion_position(position: usize) -> Result<u64, CompletionHandoffError> {
    u64::try_from(position).map_err(|_error| {
        CompletionHandoffError::new(
            CompletionHandoffErrorKind::ControlPositionOverflow,
            format!("control position {position} does not fit u64"),
        )
    })
}
