//! Typed action identities, descriptors, wire envelopes, validation, and 9P
//! protocol directories (`/.actions/<group>/<name>`).

pub mod cli;

use std::fmt;
use std::io;
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::{Control, Entry, Invocation, Listing, Reader, Stream, View, Wake};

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

/// Pre-compiled JSON Schema validator for repeated [`Action`] invocations.
pub struct CompiledSchema {
    validator: Result<jsonschema::Validator, String>,
}

impl CompiledSchema {
    /// Compiles `schema` (JSON Schema draft-07 / 2020-12) once for reuse.
    #[must_use]
    pub fn new(schema: &Value) -> Self {
        Self {
            validator: jsonschema::validator_for(schema).map_err(|error| error.to_string()),
        }
    }

    /// Validates `input` against this pre-compiled schema.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] with [`ActionErrorCode::ValidationFailed`] when
    /// `input` violates the schema, or [`ActionErrorCode::Internal`] when the
    /// schema itself failed to compile.
    pub fn validate(&self, input: &Value) -> Result<(), ActionError> {
        let validator = self.validator.as_ref().map_err(|error| {
            ActionError::new(
                ActionErrorCode::Internal,
                format!("invalid action input schema: {error}"),
            )
        })?;
        if let Err(error) = validator.validate(input) {
            let raw_path = error.instance_path.to_string();
            let field =
                (!raw_path.is_empty()).then(|| raw_path.trim_start_matches('/').replace('/', "."));
            let message = match &field {
                Some(field) => format!("{field}: {error}"),
                None => error.to_string(),
            };
            return Err(ActionError::validation(message, field));
        }
        Ok(())
    }
}

/// Validates `input` against `schema` (JSON Schema draft-07 / 2020-12).
///
/// # Errors
///
/// Returns [`ActionError`] with [`ActionErrorCode::ValidationFailed`] when
/// `input` violates `schema`, or [`ActionErrorCode::Internal`] when `schema`
/// itself cannot be compiled.
pub fn validate_input(schema: &Value, input: &Value) -> Result<(), ActionError> {
    CompiledSchema::new(schema).validate(input)
}

/// Result returned by [`Action::invoke`] to the 9P action endpoint.
pub enum ActionOutcome {
    /// Immediate synchronous result returned in-band.
    Sync(Value),
    /// Asynchronous invocation admitted durably.
    Admitted {
        /// Observable invocation state handle.
        invocation: Arc<Invocation>,
        /// Optional external resource path (defaults to `<protocol_path>/<id>`).
        resource_path: Option<String>,
    },
    /// Semantic, validation, or admission refusal serialized into JSON.
    Refused(ActionError),
}

/// Host-owned typed action served at `/.actions/<group>/<name>`.
pub trait Action: Send + Sync {
    /// Returns the action descriptor.
    fn spec(&self) -> ActionSpec;

    /// Validates and runs or admits an invocation.
    ///
    /// # Errors
    ///
    /// Returns an I/O error only for fatal host failures; validation,
    /// refusal, or idempotency errors should return [`ActionOutcome::Refused`].
    fn invoke(&self, key: Option<&str>, input: Value) -> io::Result<ActionOutcome>;

    /// Validates and runs or admits an invocation with caller trust context
    /// (`trusted = true` on the named runtime socket, `false` on the private
    /// VM/lease socket).
    ///
    /// # Errors
    ///
    /// Returns an I/O error only for fatal host failures.
    fn invoke_with_trust(
        &self,
        key: Option<&str>,
        input: Value,
        _trusted: bool,
    ) -> io::Result<ActionOutcome> {
        self.invoke(key, input)
    }

    /// Looks up a retained async invocation belonging to this action.
    fn invocation(&self, _id: &str) -> Option<Arc<Invocation>> {
        None
    }

    /// Lists retained async invocations belonging to this action.
    fn invocations(&self) -> Vec<Arc<Invocation>> {
        Vec::new()
    }
}

/// Builds a 9P directory entry serving `action.json`, `call`, and dynamic
/// `{invocation}/` subdirectories for `action`.
#[must_use]
pub fn action_entry(action: Arc<dyn Action>, protocol_path: impl Into<String>) -> Entry {
    Entry::Directory(Arc::new(ActionDirectory {
        action,
        protocol_path: protocol_path.into(),
    }))
}

struct ActionDirectory {
    action: Arc<dyn Action>,
    protocol_path: String,
}

impl Listing for ActionDirectory {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let mut entries = vec![
            (
                "action.json".to_owned(),
                Entry::View(Arc::new(ActionSpecView(Arc::clone(&self.action)))),
            ),
            (
                "call".to_owned(),
                Entry::Control(Arc::new(ActionCallControl {
                    action: Arc::clone(&self.action),
                    protocol_path: self.protocol_path.clone(),
                })),
            ),
        ];
        for inv in self.action.invocations() {
            entries.push((inv.id().to_owned(), invocation_entry(inv)));
        }
        Ok(entries)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        match name {
            "action.json" => Ok(Some(Entry::View(Arc::new(ActionSpecView(Arc::clone(
                &self.action,
            )))))),
            "call" => Ok(Some(Entry::Control(Arc::new(ActionCallControl {
                action: Arc::clone(&self.action),
                protocol_path: self.protocol_path.clone(),
            })))),
            other => Ok(self.action.invocation(other).map(invocation_entry)),
        }
    }
}

struct ActionSpecView(Arc<dyn Action>);

impl View for ActionSpecView {
    fn read(&self) -> io::Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(&self.0.spec()).map_err(io::Error::other)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

struct ActionCallControl {
    action: Arc<dyn Action>,
    protocol_path: String,
}

impl Control for ActionCallControl {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        self.write_with_trust(line, true)
    }

    fn write_with_trust(&self, line: &[u8], trusted: bool) -> io::Result<Vec<u8>> {
        let request: ActionRequest = match serde_json::from_slice(line) {
            Ok(req) => req,
            Err(error) => {
                return serialize_reply(&ActionReply::refused(ActionError::validation(
                    format!("invalid action request frame: {error}"),
                    None,
                )));
            }
        };
        if let Some(key) = &request.key
            && (key.is_empty() || key.len() > 128)
        {
            return serialize_reply(&ActionReply::refused(ActionError::new(
                ActionErrorCode::InvalidKey,
                "idempotency key must be 1..=128 bytes",
            )));
        }

        let outcome =
            match self
                .action
                .invoke_with_trust(request.key.as_deref(), request.input, trusted)
            {
                Ok(outcome) => outcome,
                Err(error) => ActionOutcome::Refused(ActionError::new(
                    ActionErrorCode::Internal,
                    error.to_string(),
                )),
            };

        let reply = match outcome {
            ActionOutcome::Sync(result) => ActionReply::sync(result),
            ActionOutcome::Admitted {
                invocation,
                resource_path,
            } => {
                let id = invocation.id().to_owned();
                let state = invocation.state();
                let path = resource_path.unwrap_or_else(|| {
                    format!("{}/{id}", self.protocol_path.trim_end_matches('/'))
                });
                ActionReply::admitted(id, path, state)
            }
            ActionOutcome::Refused(error) => ActionReply::refused(error),
        };
        serialize_reply(&reply)
    }
}

fn serialize_reply(reply: &ActionReply) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(reply).map_err(io::Error::other)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Builds a 9P directory entry (`input`, `status`, blocking `result`, `ctl`)
/// backed by `invocation`.
pub(crate) fn invocation_entry(invocation: Arc<Invocation>) -> Entry {
    Entry::Directory(Arc::new(InvocationDirectory(invocation)))
}

struct InvocationDirectory(Arc<Invocation>);

impl Listing for InvocationDirectory {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(vec![
            (
                "input".to_owned(),
                Entry::View(Arc::new(InvocationView(Arc::clone(&self.0), true))),
            ),
            (
                "status".to_owned(),
                Entry::View(Arc::new(InvocationView(Arc::clone(&self.0), false))),
            ),
            (
                "result".to_owned(),
                Entry::Stream(Arc::new(InvocationResultStream(Arc::clone(&self.0)))),
            ),
            (
                "ctl".to_owned(),
                Entry::Control(Arc::new(InvocationControl(Arc::clone(&self.0)))),
            ),
        ])
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        Ok(match name {
            "input" => Some(Entry::View(Arc::new(InvocationView(
                Arc::clone(&self.0),
                true,
            )))),
            "status" => Some(Entry::View(Arc::new(InvocationView(
                Arc::clone(&self.0),
                false,
            )))),
            "result" => Some(Entry::Stream(Arc::new(InvocationResultStream(Arc::clone(
                &self.0,
            ))))),
            "ctl" => Some(Entry::Control(Arc::new(InvocationControl(Arc::clone(
                &self.0,
            ))))),
            _other => None,
        })
    }
}

struct InvocationView(Arc<Invocation>, bool);

impl View for InvocationView {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(if self.1 {
            self.0.input()
        } else {
            self.0.status()
        })
    }
}

struct InvocationResultStream(Arc<Invocation>);

impl Stream for InvocationResultStream {
    fn open(&self) -> io::Result<Box<dyn Reader>> {
        Ok(Box::new(InvocationResultReader {
            invocation: Arc::clone(&self.0),
            snapshot: None,
        }))
    }
}

struct InvocationResultReader {
    invocation: Arc<Invocation>,
    snapshot: Option<Arc<Vec<u8>>>,
}

impl Reader for InvocationResultReader {
    fn read(&mut self, offset: u64, count: u32) -> io::Result<Option<Vec<u8>>> {
        if self.snapshot.is_none() {
            let Some(bytes) = self.invocation.current_result() else {
                return Ok(None);
            };
            self.snapshot = Some(bytes);
        }
        let bytes = self.snapshot.as_ref().expect("checked above");
        let start = usize::try_from(offset)
            .unwrap_or(bytes.len())
            .min(bytes.len());
        let end = start.saturating_add(count as usize).min(bytes.len());
        Ok(Some(bytes[start..end].to_vec()))
    }

    fn wake(&self) -> Wake {
        self.invocation.wake()
    }
}

struct InvocationControl(Arc<Invocation>);

impl Control for InvocationControl {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        let trimmed = std::str::from_utf8(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
            .trim();
        let cancel = trimmed == "cancel"
            || serde_json::from_str::<Value>(trimmed)
                .ok()
                .and_then(|v| v.get("op").and_then(Value::as_str).map(str::to_owned))
                .as_deref()
                == Some("cancel");
        if !cancel {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invocation ctl accepts 'cancel' or {\"op\":\"cancel\"}",
            ));
        }
        self.0.cancel();
        Ok(b"{\"cancelled\":true}\n".to_vec())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn action_id_parses_canonical_ids_paths_and_dotted_mcp_names() {
        let id: ActionId = "gmail.search_threads".parse().unwrap();
        assert_eq!(id.group(), "gmail");
        assert_eq!(id.name(), "search_threads");
        assert_eq!(id.tool_path(), "/tools/gmail/search_threads");
        assert_eq!(id.protocol_path(), "/.actions/gmail/search_threads");
        assert_eq!(
            ActionId::from_path("/tools/gmail/search_threads").unwrap(),
            id
        );
        assert_eq!(
            ActionId::from_path("/.actions/gmail/search_threads/").unwrap(),
            id
        );

        let dotted = ActionId::new("example", "tools.search").unwrap();
        assert_eq!(dotted.as_str(), "example.tools.search");
        assert_eq!(dotted.as_str().parse::<ActionId>().unwrap(), dotted);
    }

    #[test]
    fn request_and_reply_round_trip_and_validate_schema() {
        let modern: ActionRequest =
            serde_json::from_value(json!({"key": "k1", "input": {"q": "9p"}})).unwrap();
        let legacy: ActionRequest =
            serde_json::from_value(json!({"id": "k1", "input": {"q": "9p"}})).unwrap();
        assert_eq!(modern, legacy);

        for reply in [
            ActionReply::admitted(
                "inv-1",
                "/.actions/gmail/search_threads/inv-1",
                InvocationState::Running,
            ),
            ActionReply::refused(ActionError::validation(
                "missing query",
                Some("query".to_owned()),
            )),
        ] {
            let text = serde_json::to_string(&reply).unwrap();
            assert_eq!(serde_json::from_str::<ActionReply>(&text).unwrap(), reply);
        }

        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["query"],
            "properties": {
                "query": { "type": "string", "minLength": 1 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 20 }
            }
        });
        assert!(validate_input(&schema, &json!({"query": "9P", "limit": 5})).is_ok());
        let bad = validate_input(&schema, &json!({"query": "9P", "limit": 99})).unwrap_err();
        assert_eq!(bad.code, ActionErrorCode::ValidationFailed);
        assert_eq!(bad.field.as_deref(), Some("limit"));
    }
}
