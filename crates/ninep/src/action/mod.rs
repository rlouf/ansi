//! Action validation and server-side protocol directories.
use crate::{Control, Entry, Invocation, Listing, Reader, Stream, View, Wake};
pub use ansi_transport::action::*;
use serde_json::Value;
use std::io;
use std::sync::Arc;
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
