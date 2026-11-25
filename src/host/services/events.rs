//! Exposes event inspection and staged event/wait/cancel proposals at `/events/`
//! inside a session's 9P namespace.
//!
//! Instead of giving event-driven models separate function-calling tools,
//! `/events/` keeps Bash as the single action tool everywhere. Writes to
//! `/events/publish`, `/events/wait`, and `/events/cancel` are validated
//! immediately (declaration, opt-in JSON Schema, RFC 3339 timestamps, and
//! delegation guardrails) and staged in memory for the current run; the runtime
//! commits them atomically through Dispatch only after the turn and any
//! workspace landing succeed.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use ansi_dispatch::{AttemptControl, QueueItemId, publish_event_handle, wait_handle};
use ansi_journal::Event;
use ansi_ninep::{Control, Entry, Listing, View};
use serde_json::{Map, Value, json};

const HELP: &str = "ANSI event namespace (/events)\n\n\
Read /events/trigger.json for the event that triggered this turn.\n\
List /events/schemas/ and read /events/schemas/<type>.json for the event types this agent may publish.\n\
Read /events/pending to inspect proposals already staged for this turn.\n\n\
Write one JSON line to stage a proposal (committed atomically only when this turn and any workspace landing succeed):\n\
  /events/publish  {\"type\":\"<event_type>\",\"payload\":{...},\"at\"?:\"<RFC3339>\"}\n\
  /events/wait     {\"type\":\"<event_type>\",\"fields\"?:{...},\"deadline\"?:\"<RFC3339>\"}\n\
  /events/cancel   {\"handle\":\"<wait_or_pub_handle>\",\"reason\"?:\"...\"}\n";

/// Per-run configuration installed into a session's [`EventsView`] before its
/// agent loop starts.
#[derive(Clone, Debug)]
pub(in crate::host) struct EventRunConfig {
    /// Queue item that owns this attempt; used to derive deterministic handles.
    pub queue_item_id: QueueItemId,
    /// Slug of the active agent.
    pub agent_slug: String,
    /// Session identifier of the active run.
    pub session_id: String,
    /// Triggering journal event for this turn.
    pub trigger: Event,
    /// Allowed publishable event types mapped to their optional JSON Schema.
    pub publishable: BTreeMap<String, Option<Map<String, Value>>>,
    /// Whether this session may stage `publish` and `wait` proposals.
    ///
    /// Delegated child sessions set this to `false` so children cannot fire
    /// outbound events or waits directly and must return results to their parent.
    pub allow_publish: bool,
}

#[derive(Default)]
struct RunState {
    config: Option<EventRunConfig>,
    trigger_bytes: Option<Vec<u8>>,
    staged: Vec<AttemptControl>,
    next_position: u64,
}

/// Holds the active run's trigger, publishable schemas, and staged controls
/// for one session's `/events/` directory.
#[derive(Default)]
pub(in crate::host) struct EventsView {
    state: Arc<Mutex<RunState>>,
}

impl EventsView {
    /// Installs a fresh run configuration and clears any previously staged
    /// controls so each turn starts clean.
    pub(in crate::host) fn begin_run(&self, config: EventRunConfig) -> io::Result<()> {
        let trigger_doc = json!({
            "id": config.trigger.id,
            "type": config.trigger.event_type,
            "source": config.trigger.source,
            "payload": config.trigger.payload,
            "caused_by": config.trigger.caused_by,
            "session_id": config.trigger.session_id,
            "run_id": config.trigger.run_id,
            "turn_id": config.trigger.turn_id,
            "timestamp_ms": config.trigger.timestamp_ms,
        });
        let mut state = self.state.lock().map_err(super::poison)?;
        state.trigger_bytes = Some(super::super::documents::line(&trigger_doc));
        state.config = Some(config);
        state.staged.clear();
        state.next_position = 0;
        Ok(())
    }

    /// Drains and returns all staged controls for atomic commit on turn success.
    pub(in crate::host) fn take_staged(&self) -> io::Result<Vec<AttemptControl>> {
        let mut state = self.state.lock().map_err(super::poison)?;
        let staged = std::mem::take(&mut state.staged);
        state.config = None;
        Ok(staged)
    }

    /// Drops any staged controls when a turn fails, cancels, or conflicts.
    pub(in crate::host) fn clear_staged(&self) -> io::Result<()> {
        let mut state = self.state.lock().map_err(super::poison)?;
        state.staged.clear();
        state.config = None;
        Ok(())
    }
}

impl Listing for EventsView {
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        for (known, entry) in self.entries()? {
            if known == name {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(vec![
            ("help".to_owned(), Entry::View(Arc::new(HelpView))),
            (
                "trigger.json".to_owned(),
                Entry::View(Arc::new(TriggerView {
                    state: Arc::clone(&self.state),
                })),
            ),
            (
                "schemas".to_owned(),
                Entry::Directory(Arc::new(SchemasDir {
                    state: Arc::clone(&self.state),
                })),
            ),
            (
                "publish".to_owned(),
                Entry::Control(Arc::new(PublishControl {
                    state: Arc::clone(&self.state),
                })),
            ),
            (
                "wait".to_owned(),
                Entry::Control(Arc::new(WaitControl {
                    state: Arc::clone(&self.state),
                })),
            ),
            (
                "cancel".to_owned(),
                Entry::Control(Arc::new(CancelControl {
                    state: Arc::clone(&self.state),
                })),
            ),
            (
                "pending".to_owned(),
                Entry::View(Arc::new(PendingView {
                    state: Arc::clone(&self.state),
                })),
            ),
        ])
    }
}

struct HelpView;

impl View for HelpView {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(HELP.as_bytes().to_vec())
    }
}

struct TriggerView {
    state: Arc<Mutex<RunState>>,
}

impl View for TriggerView {
    fn read(&self) -> io::Result<Vec<u8>> {
        let state = self.state.lock().map_err(super::poison)?;
        match &state.trigger_bytes {
            Some(bytes) => Ok(bytes.clone()),
            None => Ok(super::super::documents::line(&json!({"status": "none"}))),
        }
    }
}

struct SchemasDir {
    state: Arc<Mutex<RunState>>,
}

impl Listing for SchemasDir {
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let Some(event_type) = name.strip_suffix(".json") else {
            return Ok(None);
        };
        let state = self.state.lock().map_err(super::poison)?;
        let Some(config) = &state.config else {
            return Ok(None);
        };
        let Some(schema) = config.publishable.get(event_type) else {
            return Ok(None);
        };
        let bytes = schema_document(schema.as_ref());
        Ok(Some(Entry::View(Arc::new(StaticView(bytes)))))
    }

    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let state = self.state.lock().map_err(super::poison)?;
        let Some(config) = &state.config else {
            return Ok(Vec::new());
        };
        Ok(config
            .publishable
            .iter()
            .map(|(event_type, schema)| {
                (
                    format!("{event_type}.json"),
                    Entry::View(Arc::new(StaticView(schema_document(schema.as_ref())))),
                )
            })
            .collect())
    }
}

fn schema_document(schema: Option<&Map<String, Value>>) -> Vec<u8> {
    match schema {
        Some(object) => super::super::documents::line(&Value::Object(object.clone())),
        None => super::super::documents::line(&json!({})),
    }
}

struct StaticView(Vec<u8>);

impl View for StaticView {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(self.0.clone())
    }
}

struct PendingView {
    state: Arc<Mutex<RunState>>,
}

impl View for PendingView {
    fn read(&self) -> io::Result<Vec<u8>> {
        let state = self.state.lock().map_err(super::poison)?;
        let mut bytes = Vec::new();
        for control in &state.staged {
            let line = match control {
                AttemptControl::Publish {
                    handle,
                    event_type,
                    payload,
                    at,
                    position,
                } => json!({
                    "kind": "publish",
                    "handle": handle,
                    "type": event_type,
                    "payload": payload,
                    "at": at,
                    "position": position,
                }),
                AttemptControl::Wait {
                    handle,
                    event_type,
                    fields,
                    deadline,
                    position,
                } => json!({
                    "kind": "wait",
                    "handle": handle,
                    "type": event_type,
                    "fields": fields,
                    "deadline": deadline,
                    "position": position,
                }),
                AttemptControl::Cancel {
                    handle,
                    reason,
                    position,
                    ..
                } => json!({
                    "kind": "cancel",
                    "handle": handle,
                    "reason": reason,
                    "position": position,
                }),
            };
            bytes.extend_from_slice(&super::super::documents::line(&line));
        }
        Ok(bytes)
    }
}

struct PublishControl {
    state: Arc<Mutex<RunState>>,
}

impl Control for PublishControl {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        let object = parse_object_line(line)?;
        let event_type = required_string(&object, "type")?;
        let payload = match object.get("payload") {
            Some(Value::Object(payload)) => payload.clone(),
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "publish payload must be a JSON object",
                ));
            }
            None => Map::new(),
        };
        let at = optional_rfc3339(&object, "at")?;
        let mut state = self.state.lock().map_err(super::poison)?;
        let Some(config) = state.config.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no active agent run is staging events in this session",
            ));
        };
        if !config.allow_publish {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "delegated child sessions cannot publish events directly; return results to the parent session",
            ));
        }
        let Some(schema) = config.publishable.get(&event_type) else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "agent {:?} is not declared to publish event {:?}",
                    config.agent_slug, event_type
                ),
            ));
        };
        if let Some(schema) = schema {
            validate_payload_schema(&event_type, schema, &payload)?;
        }
        let queue_item_id = config.queue_item_id.clone();
        let position = state.next_position;
        state.next_position = state
            .next_position
            .checked_add(1)
            .ok_or_else(|| io::Error::other("staged event position overflow"))?;
        let handle = publish_event_handle(&queue_item_id, position)
            .as_str()
            .to_owned();
        state.staged.push(AttemptControl::publish(
            handle.clone(),
            event_type.clone(),
            payload,
            at,
            position,
        ));
        Ok(super::super::documents::line(&json!({
            "staged": true,
            "kind": "publish",
            "handle": handle,
            "type": event_type,
            "position": position,
        })))
    }
}

struct WaitControl {
    state: Arc<Mutex<RunState>>,
}

impl Control for WaitControl {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        let object = parse_object_line(line)?;
        let event_type = required_string(&object, "type")?;
        let fields = match object.get("fields") {
            Some(Value::Object(fields)) => fields.clone(),
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "wait fields must be a JSON object",
                ));
            }
            None => Map::new(),
        };
        let deadline = optional_rfc3339(&object, "deadline")?;
        let mut state = self.state.lock().map_err(super::poison)?;
        let Some(config) = state.config.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no active agent run is staging events in this session",
            ));
        };
        if !config.allow_publish {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "delegated child sessions cannot schedule event waits directly",
            ));
        }
        let queue_item_id = config.queue_item_id.clone();
        let position = state.next_position;
        state.next_position = state
            .next_position
            .checked_add(1)
            .ok_or_else(|| io::Error::other("staged event position overflow"))?;
        let handle = wait_handle(&queue_item_id, position).as_str().to_owned();
        state.staged.push(AttemptControl::wait(
            handle.clone(),
            event_type.clone(),
            fields,
            deadline,
            position,
        ));
        Ok(super::super::documents::line(&json!({
            "staged": true,
            "kind": "wait",
            "handle": handle,
            "type": event_type,
            "position": position,
        })))
    }
}

struct CancelControl {
    state: Arc<Mutex<RunState>>,
}

impl Control for CancelControl {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        let object = parse_object_line(line)?;
        let handle = required_string(&object, "handle")?;
        let reason = match object.get("reason") {
            Some(Value::String(reason)) if !reason.trim().is_empty() => Some(reason.clone()),
            Some(Value::Null) | None => None,
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cancel reason must be a non-empty string",
                ));
            }
        };
        let mut state = self.state.lock().map_err(super::poison)?;
        let Some(config) = state.config.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no active agent run is staging events in this session",
            ));
        };
        let agent_slug = config.agent_slug.clone();
        let session_id = config.session_id.clone();
        let position = state.next_position;
        state.next_position = state
            .next_position
            .checked_add(1)
            .ok_or_else(|| io::Error::other("staged event position overflow"))?;
        state.staged.push(AttemptControl::cancel(
            handle.clone(),
            reason,
            agent_slug,
            session_id,
            position,
        ));
        Ok(super::super::documents::line(&json!({
            "staged": true,
            "kind": "cancel",
            "handle": handle,
            "position": position,
        })))
    }
}

fn parse_object_line(line: &[u8]) -> io::Result<Map<String, Value>> {
    let value: Value = serde_json::from_slice(line)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected one JSON object per line",
        )),
    }
}

fn required_string(object: &Map<String, Value>, field: &str) -> io::Result<String> {
    match object.get(field) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{field} must be a non-empty string"),
        )),
    }
}

fn optional_rfc3339(object: &Map<String, Value>, field: &str) -> io::Result<Option<String>> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            chrono::DateTime::parse_from_rfc3339(text).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{field} must be an RFC 3339 timestamp: {error}"),
                )
            })?;
            Ok(Some(text.clone()))
        }
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{field} must be an RFC 3339 timestamp string"),
        )),
    }
}

fn validate_payload_schema(
    event_type: &str,
    schema: &Map<String, Value>,
    payload: &Map<String, Value>,
) -> io::Result<()> {
    let schema_value = Value::Object(schema.clone());
    let validator = jsonschema::validator_for(&schema_value).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("event {event_type:?} has an invalid schema: {error}"),
        )
    })?;
    let instance = Value::Object(payload.clone());
    let errors: Vec<String> = validator
        .iter_errors(&instance)
        .map(|error| error.to_string())
        .collect();
    if !errors.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "payload for event {event_type:?} failed schema validation: {}",
                errors.join("; ")
            ),
        ));
    }
    Ok(())
}
