//! Typed action protocol directories and invocation views over 9P.
//!
//! Each mounted [`Action`] is projected as a directory (`/.actions/<group>/<name>`)
//! exposing `action.json`, `call` (which always returns a structured JSON
//! [`ActionReply`] on semantic, validation, or grant errors instead of raw
//! POSIX errnos), and any admitted async `{invocation}/` handles.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use ansi_action::{
    ActionError, ActionErrorCode, ActionReply, ActionRequest, ActionSpec, InvocationState,
    validate_input,
};
use serde_json::Value;

use crate::{Control, Entry, Invocation, Listing, Reader, Stream, View, Wake};

/// Result returned by [`Action::invoke`] to the 9P action endpoint.
pub enum ActionOutcome {
    /// Immediate synchronous result.
    Sync {
        /// Structured JSON output payload.
        result: Value,
    },
    /// Asynchronous invocation admitted durably.
    Async {
        /// Observable invocation state handle.
        invocation: Arc<Invocation>,
        /// Initial state (`Running`).
        state: InvocationState,
        /// Optional external resource path (defaults to `<protocol_path>/<id>`).
        resource_path: Option<String>,
    },
    /// Semantic, validation, or grant refusal serialized into JSON.
    Refused(ActionError),
}

/// Host-owned typed action served at `/.actions/<group>/<name>`.
pub trait Action: Send + Sync {
    /// Returns the action descriptor.
    fn spec(&self) -> ActionSpec;

    /// Invokes the action after schema validation passes.
    ///
    /// # Errors
    ///
    /// Returns an I/O error only for transport or fatal host failures;
    /// semantic, grant, or input errors should return
    /// [`ActionOutcome::Refused`].
    fn invoke(&self, key: Option<&str>, input: Value) -> io::Result<ActionOutcome>;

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
    let dir = Arc::new(ActionDirectory {
        action,
        protocol_path: protocol_path.into(),
        invocations: Arc::new(Mutex::new(BTreeMap::new())),
    });
    Entry::Directory(dir)
}

struct ActionDirectory {
    action: Arc<dyn Action>,
    protocol_path: String,
    invocations: Arc<Mutex<BTreeMap<String, Arc<Invocation>>>>,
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
                    invocations: Arc::clone(&self.invocations),
                })),
            ),
        ];
        let mut seen = BTreeMap::new();
        for inv in self.action.invocations() {
            seen.insert(inv.id().to_owned(), inv);
        }
        let guard = self
            .invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for (id, inv) in guard.iter() {
            seen.entry(id.clone()).or_insert_with(|| Arc::clone(inv));
        }
        for (id, inv) in seen {
            entries.push((id, invocation_entry(inv)));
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
                invocations: Arc::clone(&self.invocations),
            })))),
            other => {
                if let Some(inv) = self.action.invocation(other) {
                    return Ok(Some(invocation_entry(inv)));
                }
                let guard = self
                    .invocations
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Ok(guard
                    .get(other)
                    .map(|inv| invocation_entry(Arc::clone(inv))))
            }
        }
    }
}

struct ActionSpecView(Arc<dyn Action>);

impl View for ActionSpecView {
    fn read(&self) -> io::Result<Vec<u8>> {
        let spec = self.0.spec();
        let mut bytes = serde_json::to_vec(&spec).map_err(io::Error::other)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

struct ActionCallControl {
    action: Arc<dyn Action>,
    protocol_path: String,
    invocations: Arc<Mutex<BTreeMap<String, Arc<Invocation>>>>,
}

impl Control for ActionCallControl {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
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
                false,
            )));
        }

        let spec = self.action.spec();
        if let Err(error) = validate_input(&spec.input_schema, &request.input) {
            return serialize_reply(&ActionReply::refused(error));
        }

        let outcome = match self.action.invoke(request.key.as_deref(), request.input) {
            Ok(outcome) => outcome,
            Err(error) => ActionOutcome::Refused(ActionError::new(
                ActionErrorCode::Internal,
                error.to_string(),
                false,
            )),
        };

        let reply = match outcome {
            ActionOutcome::Sync { result } => ActionReply::sync(result),
            ActionOutcome::Async {
                invocation,
                state,
                resource_path,
            } => {
                let id = invocation.id().to_owned();
                let path = resource_path.unwrap_or_else(|| {
                    format!("{}/{id}", self.protocol_path.trim_end_matches('/'))
                });
                self.invocations
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id.clone(), invocation);
                ActionReply::async_admitted(id, path, state)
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
                Entry::View(Arc::new(InvocationView {
                    invocation: Arc::clone(&self.0),
                    kind: InvocationField::Input,
                })),
            ),
            (
                "status".to_owned(),
                Entry::View(Arc::new(InvocationView {
                    invocation: Arc::clone(&self.0),
                    kind: InvocationField::Status,
                })),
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
            "input" => Some(Entry::View(Arc::new(InvocationView {
                invocation: Arc::clone(&self.0),
                kind: InvocationField::Input,
            }))),
            "status" => Some(Entry::View(Arc::new(InvocationView {
                invocation: Arc::clone(&self.0),
                kind: InvocationField::Status,
            }))),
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

#[derive(Clone, Copy)]
enum InvocationField {
    Input,
    Status,
}

struct InvocationView {
    invocation: Arc<Invocation>,
    kind: InvocationField,
}

impl View for InvocationView {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(match self.kind {
            InvocationField::Input => self.invocation.input(),
            InvocationField::Status => self.invocation.status(),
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
