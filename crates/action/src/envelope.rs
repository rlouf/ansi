//! Wire request, structured reply envelope, lifecycle states, and resource
//! references shared by `ansi-invoke`, 9P action endpoints, and the host runtime.
//!
//! Returning structured [`ActionReply::Refused`] JSON on semantic, validation,
//! and grant errors avoids Linux 9P2000.L `Rlerror` collapsing diagnostic
//! messages into bare POSIX errnos.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One framed action invocation request written to `<action>/call`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    /// Optional client-supplied idempotency key (accepted under either `key`
    /// or legacy `id` for compatibility with `ansi-namespace-v0`).
    #[serde(default, alias = "id", skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Typed JSON arguments validated against [`crate::ActionSpec::input_schema`].
    pub input: Value,
}

/// Lifecycle state of an admitted invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvocationState {
    /// Authorized and durably admitted in the journal.
    Admitted,
    /// Executing asynchronously on a worker.
    Running,
    /// Completed successfully.
    Succeeded,
    /// Failed with an execution or remote service error.
    Failed,
    /// Cancelled explicitly before completion.
    Cancelled,
    /// Interrupted after admission; remote outcome is ambiguous.
    Unknown,
    /// Refused by grants or validation.
    Denied,
}

impl InvocationState {
    /// Returns the stable lowercase state label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
            Self::Denied => "denied",
        }
    }

    /// Returns `true` when this state is terminal (no further transitions).
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Unknown | Self::Denied
        )
    }
}

/// Machine-readable classification of why an action was refused or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionErrorCode {
    /// Input failed JSON Schema or local domain validation.
    ValidationFailed,
    /// Caller lacks grant for the requested action.
    Denied,
    /// Idempotency key was missing or malformed.
    InvalidKey,
    /// Idempotency key was already admitted with different input.
    KeyConflict,
    /// Target action or resource does not exist in caller's namespace.
    NotFound,
    /// Precondition failed (e.g. context not prepared or harness pin protected).
    PreconditionFailed,
    /// Action execution failed.
    ExecutionFailed,
    /// Action was cancelled before completion.
    Cancelled,
    /// Runtime stopped after admission; remote outcome is unknown.
    OutcomeUnknown,
    /// Unexpected host error.
    Internal,
}

/// Structured error carried inside [`ActionReply::Refused`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionError {
    /// Machine-readable error category.
    pub code: ActionErrorCode,
    /// Actionable human- and agent-readable explanation.
    pub message: String,
    /// JSON Pointer or dotted field name when the error targets one input field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Whether retrying with the same input/key is safe or sensible.
    #[serde(default)]
    pub retryable: bool,
}

impl ActionError {
    /// Creates a validation error optionally pointing at a single input field.
    #[must_use]
    pub fn validation(message: impl Into<String>, field: Option<String>) -> Self {
        Self {
            code: ActionErrorCode::ValidationFailed,
            message: message.into(),
            field,
            retryable: false,
        }
    }

    /// Creates a grant denial error.
    #[must_use]
    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            code: ActionErrorCode::Denied,
            message: message.into(),
            field: None,
            retryable: false,
        }
    }

    /// Creates a generic error with explicit code and retryability.
    #[must_use]
    pub fn new(code: ActionErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            field: None,
            retryable,
        }
    }
}

/// Structured reply line returned on the open `<action>/call` handle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ActionReply {
    /// Synchronous immediate action completed in-band.
    Sync {
        /// Always `true`.
        ok: bool,
        /// Structured result payload.
        result: Value,
    },
    /// Asynchronous invocation admitted durably.
    Async {
        /// Always `true`.
        ok: bool,
        /// Invocation identifier / receipt key.
        invocation_id: String,
        /// Protocol path where `input`, `status`, and blocking `result` live.
        resource_path: String,
        /// Initial invocation state (`running`).
        state: InvocationState,
    },
    /// Structured refusal (validation, grant denial, key conflict, precondition).
    Refused {
        /// Always `false`.
        ok: bool,
        /// Detailed structured error payload.
        error: ActionError,
    },
}

impl ActionReply {
    /// Builds a successful synchronous reply.
    #[must_use]
    pub fn sync(result: Value) -> Self {
        Self::Sync { ok: true, result }
    }

    /// Builds an admitted asynchronous reply.
    #[must_use]
    pub fn async_admitted(
        invocation_id: impl Into<String>,
        resource_path: impl Into<String>,
        state: InvocationState,
    ) -> Self {
        Self::Async {
            ok: true,
            invocation_id: invocation_id.into(),
            resource_path: resource_path.into(),
            state,
        }
    }

    /// Builds a structured refusal reply.
    #[must_use]
    pub fn refused(error: ActionError) -> Self {
        Self::Refused { ok: false, error }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn request_accepts_both_key_and_legacy_id() {
        let modern: ActionRequest =
            serde_json::from_value(json!({"key": "k1", "input": {"q": "9p"}})).unwrap();
        let legacy: ActionRequest =
            serde_json::from_value(json!({"id": "k1", "input": {"q": "9p"}})).unwrap();
        assert_eq!(modern, legacy);
    }

    #[test]
    fn reply_variants_round_trip() {
        let replies = [
            ActionReply::sync(json!({"ok": true})),
            ActionReply::async_admitted(
                "inv-1",
                "/.actions/gmail/search_threads/inv-1",
                InvocationState::Running,
            ),
            ActionReply::refused(ActionError::validation(
                "missing query",
                Some("query".to_owned()),
            )),
        ];
        for reply in replies {
            let text = serde_json::to_string(&reply).unwrap();
            let decoded: ActionReply = serde_json::from_str(&text).unwrap();
            assert_eq!(decoded, reply);
        }
    }
}
