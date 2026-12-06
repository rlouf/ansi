//! Wire records for typed actions.
#[cfg(feature = "invoke")]
pub mod cli;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::{fmt, str::FromStr};
/// Current wire schema version of [`ActionSpec`].
pub const ACTION_SPEC_VERSION: u32 = 1;

/// Why a string is not a valid canonical [`ActionId`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionIdError(String);

impl fmt::Display for ActionIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ActionIdError {}

/// Canonical identifier for a mounted external tool (`<group>.<name>`).
#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct ActionId {
    canonical: String,
    dot: usize,
}

impl ActionId {
    /// Builds a validated canonical identifier from its group and action name.
    ///
    /// # Errors
    ///
    /// Returns [`ActionIdError`] when either segment is empty, exceeds 128
    /// bytes, is `.` or `..`, or contains disallowed characters.
    pub fn new(group: impl Into<String>, name: impl Into<String>) -> Result<Self, ActionIdError> {
        let group = group.into();
        let name = name.into();
        validate_group(&group)?;
        validate_name(&name)?;
        let dot = group.len();
        let canonical = format!("{group}.{name}");
        Ok(Self { canonical, dot })
    }

    /// Returns the namespace/group prefix (for example `"gmail"`).
    #[must_use]
    pub fn group(&self) -> &str {
        &self.canonical[..self.dot]
    }

    /// Returns the action name within its group (for example `"search_threads"`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.canonical[self.dot + 1..]
    }

    /// Returns the canonical `<group>.<name>` string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.canonical
    }

    /// Returns the executable command path (`/tools/<group>/<name>`).
    #[must_use]
    pub fn tool_path(&self) -> String {
        format!("/tools/{}/{}", self.group(), self.name())
    }

    /// Returns the internal 9P action protocol directory (`/.actions/<group>/<name>`).
    #[must_use]
    pub fn protocol_path(&self) -> String {
        format!("/.actions/{}/{}", self.group(), self.name())
    }

    /// Parses an action id from `/tools/<group>/<name>`,
    /// `/.actions/<group>/<name>`, or `/<group>/<name>`.
    ///
    /// # Errors
    ///
    /// Returns [`ActionIdError`] when the path does not match a two-segment
    /// action path.
    pub fn from_path(path: &str) -> Result<Self, ActionIdError> {
        let trimmed = path.trim().trim_end_matches('/');
        let rest = trimmed
            .strip_prefix("/tools/")
            .or_else(|| trimmed.strip_prefix("/.actions/"))
            .or_else(|| trimmed.strip_prefix("tools/"))
            .or_else(|| trimmed.strip_prefix(".actions/"))
            .or_else(|| trimmed.strip_prefix('/'))
            .unwrap_or(trimmed);
        let Some((group, name)) = rest.split_once('/') else {
            return Err(ActionIdError(format!(
                "action path {path:?} must have the form /<group>/<name> or /tools/<group>/<name>"
            )));
        };
        if name.contains('/') {
            return Err(ActionIdError(format!(
                "action path {path:?} has unexpected nested segments"
            )));
        }
        Self::new(group, name)
    }
}

impl FromStr for ActionId {
    type Err = ActionIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let Some((group, name)) = value.split_once('.') else {
            return Err(ActionIdError(format!(
                "action id {value:?} must use <group>.<name> form"
            )));
        };
        Self::new(group, name)
    }
}

impl fmt::Display for ActionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.canonical)
    }
}

impl Serialize for ActionId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.canonical)
    }
}

impl<'de> Deserialize<'de> for ActionId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

fn validate_group(group: &str) -> Result<(), ActionIdError> {
    if group.is_empty() || group.len() > 128 || group == "." || group == ".." {
        return Err(ActionIdError(format!("invalid action group {group:?}")));
    }
    let mut bytes = group.bytes();
    if !matches!(bytes.next(), Some(b) if b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return Err(ActionIdError(format!(
            "action group {group:?} must start with a lowercase letter or digit"
        )));
    }
    if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') {
        return Err(ActionIdError(format!(
            "action group {group:?} must contain only lowercase letters, digits, '-' or '_'"
        )));
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), ActionIdError> {
    if name.is_empty() || name.len() > 128 || name == "." || name == ".." {
        return Err(ActionIdError(format!("invalid action name {name:?}")));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(ActionIdError(format!(
            "action name {name:?} must contain only ASCII alphanumerics, '-', '_', or '.'"
        )));
    }
    Ok(())
}

/// Machine-readable descriptor served at `/.actions/<group>/<name>/action.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionSpec {
    /// Descriptor format version ([`ACTION_SPEC_VERSION`]).
    #[serde(default = "default_version")]
    pub schema_version: u32,
    /// Stable canonical action identifier (`<group>.<name>`).
    pub id: ActionId,
    /// Human- and agent-readable summary of what the action does.
    pub description: String,
    /// JSON Schema validating the action's input payload.
    pub input_schema: Value,
    /// Optional executable path (defaults to `/tools/<group>/<name>` when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_path: Option<String>,
    /// Optional permission class label (e.g. `"read"`, `"write"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    /// Whether this action completes synchronously in-band rather than
    /// returning an asynchronous invocation receipt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub synchronous: bool,
}

impl ActionSpec {
    /// Returns the executable command path shown in `--help` and `list`.
    #[must_use]
    pub fn command_path(&self) -> String {
        self.command_path
            .clone()
            .unwrap_or_else(|| self.id.tool_path())
    }
}

const fn default_version() -> u32 {
    ACTION_SPEC_VERSION
}

/// One framed invocation request written to `<action>/call`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    /// Optional client-supplied idempotency key (also accepted under legacy `"id"`).
    #[serde(default, alias = "id", skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Typed JSON arguments validated against [`ActionSpec::input_schema`].
    pub input: Value,
}

/// Lifecycle state of an admitted invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvocationState {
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
}

impl InvocationState {
    /// Returns the stable lowercase state label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a persisted lowercase state label into [`InvocationState`].
    #[must_use]
    pub fn from_label(label: &str) -> Self {
        match label {
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Unknown,
        }
    }
}

/// Machine-readable classification of why an action was refused or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionErrorCode {
    /// Input failed JSON Schema or local domain validation.
    ValidationFailed,
    /// Action was refused by runtime state, policy, or preconditions.
    Refused,
    /// Idempotency key was empty or exceeded 128 bytes.
    InvalidKey,
    /// Idempotency key was already admitted with different input.
    KeyConflict,
    /// Target action or resource does not exist in caller's namespace.
    NotFound,
    /// Action execution failed.
    ExecutionFailed,
    /// Action was cancelled before completion.
    Cancelled,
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
    /// Dotted field path when the error targets one input field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
}

impl ActionError {
    /// Creates a validation error optionally pointing at a single input field.
    #[must_use]
    pub fn validation(message: impl Into<String>, field: Option<String>) -> Self {
        Self {
            code: ActionErrorCode::ValidationFailed,
            message: message.into(),
            field,
        }
    }

    /// Creates an error with an explicit code and message.
    #[must_use]
    pub fn new(code: ActionErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            field: None,
        }
    }
}

/// Structured reply line returned on an open `<action>/call` handle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ActionReply {
    /// Immediate synchronous action completed in-band.
    Sync {
        /// Always `true`.
        ok: bool,
        /// Structured JSON result payload.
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
    /// Structured refusal (validation, invalid key, key conflict, host error).
    Refused {
        /// Always `false`.
        ok: bool,
        /// Detailed structured error payload.
        error: ActionError,
    },
}

impl ActionReply {
    /// Builds an immediate synchronous reply.
    #[must_use]
    pub fn sync(result: Value) -> Self {
        Self::Sync { ok: true, result }
    }

    /// Builds an admitted asynchronous reply.
    #[must_use]
    pub fn admitted(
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
