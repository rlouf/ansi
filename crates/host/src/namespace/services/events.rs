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

use ansi_dispatch::{
    AttemptControl, QueueItemId, WaitArm, WaitMode, publish_event_handle, wait_handle,
};
use ansi_journal::Event;
use ansi_ninep::{
    ACTION_SPEC_VERSION, Action, ActionError, ActionErrorCode, ActionId, ActionOutcome, ActionSpec,
    CompiledSchema, Entry, Listing, View,
};
use serde_json::{Map, Value, json};

use crate::namespace::actions::stub_entry;

const HELP: &str = "ANSI event namespace (/events)\n\n\
Read /events/trigger.json for the event that triggered this turn. A turn resumed by a wait\n\
finds there what the wait received: the event, and under messages every event when there\n\
were several.\n\
List /events/schemas/ and read /events/schemas/<type>.json for the event types this agent may publish.\n\
Read /events/pending to inspect proposals already staged for this turn.\n\n\
Executable commands (committed atomically only when this turn and any workspace landing succeed; run with --help):\n\
  /events/publish --type <event_type> --payload '{...}' [--at <RFC3339>]\n\
  /events/wait --type <event_type> [--where '{...}'] [--fields '{...}'] [--deadline <RFC3339>]\n\
  /events/wait --any '[{\"type\": \"...\", \"where\": {...}}, ...]' [--deadline <RFC3339>]\n\
      Wait on several events at once: --any resumes on the first arm that gets one,\n\
      --all once every arm has one. A turn stages one wait, so list every arm in it.\n\
      An arm can also be a child session: {\"child\": \"<name or id>\"}, or\n\
      {\"children\": \"all\"} for every child still working. Spawn first, then wait:\n\
      the turn ends, holds nothing while they run, and the next turn gets their results.\n\
  /events/wait --mail [--deadline <RFC3339>]\n\
      Wait until a standing watch holds mail (see /mailbox/help). As an arm: {\"mail\": true}.\n\
  /events/cancel --handle <wait_or_pub_handle> [--reason \"...\"]\n\n\
Waiting ends the turn: the session holds nothing until an arm has an event or the deadline\n\
passes, then a new turn starts. A wait hears what arrived since this turn took its input,\n\
so nothing is missed while you work. To keep hearing a kind of event across turns, whether\n\
or not you are waiting, add a standing watch: /mailbox/help.\n";

/// Per-run configuration installed into a session's [`EventsView`] before its
/// agent loop starts.
#[derive(Clone, Debug)]
pub(crate) struct EventRunConfig {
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
    /// Whether this session may stage `publish` proposals.
    ///
    /// Delegated child sessions set this to `false`: a child returns its
    /// result to its parent and does not fire events of its own. It may
    /// still end its turn on a wait.
    pub allow_publish: bool,
    /// Looks up the session's children when a wait names them; absent when
    /// the run has no journal to read them from.
    pub children: Option<ChildResolver>,
    /// Reads the session's watches and mail; absent when the run has no
    /// journal to read them from.
    pub mail: Option<super::mailbox::MailReader>,
}

/// One child of the waiting session, as a wait on it needs to know it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ChildState {
    /// The child's session.
    pub session_id: String,
    /// The name its parent gave it, when it has one.
    pub name: Option<String>,
    /// Whether its latest turn has not been joined into its parent yet: it
    /// is queued, running, parked on a wait, or finished a moment ago.
    pub pending: bool,
    /// The journal position of its latest join.
    pub joined_cursor: Option<u64>,
}

/// Reads the children of the session a run belongs to.
#[derive(Clone)]
pub(crate) struct ChildResolver(Arc<dyn Fn() -> io::Result<Vec<ChildState>> + Send + Sync>);

impl ChildResolver {
    pub(crate) fn new(
        resolve: impl Fn() -> io::Result<Vec<ChildState>> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(resolve))
    }
}

impl std::fmt::Debug for ChildResolver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ChildResolver")
    }
}

/// The event a parent receives when a child's turn has ended.
const CHILD_JOINED: &str = "ansi.job.joined";

/// Reads the direct children of `parent` from the journal: who they are,
/// whether a turn of theirs is still to be joined, and when the last one was.
pub(crate) fn child_states(
    dispatch: &ansi_dispatch::Dispatch,
    parent: &str,
) -> io::Result<Vec<ChildState>> {
    let names = crate::Projection::new(dispatch)
        .session_names()
        .map_err(io::Error::other)?;
    let joins = dispatch
        .list_events(&ansi_journal::EventFilter {
            event_type: Some(CHILD_JOINED.to_owned()),
            session_id: Some(parent.to_owned()),
            ..ansi_journal::EventFilter::default()
        })
        .map_err(io::Error::other)?;
    let mut children = Vec::new();
    for child in crate::runtime_services::delegations(dispatch).map_err(io::Error::other)? {
        if child.parent_session != parent {
            continue;
        }
        let mine = |event: &&Event| {
            event.payload.get("session_id").and_then(Value::as_str) == Some(&child.session_id)
        };
        let joined: Vec<&str> = joins
            .iter()
            .filter(mine)
            .filter_map(|event| event.payload.get("queue_item_id").and_then(Value::as_str))
            .collect();
        let session = child
            .session_id
            .parse::<ansi_dispatch::SessionId>()
            .map_err(io::Error::other)?;
        // A child is joined when its session comes to rest, with its latest
        // turn. Until then it is working, queued, or parked on a wait.
        let turns = dispatch
            .list_session_queue_items(&session)
            .map_err(io::Error::other)?;
        let pending = turns
            .last()
            .is_some_and(|turn| !joined.contains(&turn.id().as_str()));
        children.push(ChildState {
            name: names.get(&child.session_id).cloned(),
            pending,
            joined_cursor: joins
                .iter()
                .filter(mine)
                .filter_map(|event| event.cursor)
                .max(),
            session_id: child.session_id,
        });
    }
    Ok(children)
}

/// The arm that is satisfied when `child` is next joined into its parent.
///
/// A child that is still working is awaited from where the wait listens. A
/// child whose every turn was joined before the turn began has nothing more
/// to send, so its arm listens from just before its last join and is
/// satisfied as soon as the wait exists.
fn child_arm(child: &ChildState, input_cursor: u64) -> WaitArm {
    let arm = WaitArm::new(
        CHILD_JOINED,
        Map::from_iter([("session_id".to_owned(), json!(child.session_id))]),
        Map::new(),
    );
    match child.joined_cursor {
        Some(joined) if !child.pending && joined <= input_cursor => {
            arm.listening_from(joined.saturating_sub(1))
        }
        _ => arm,
    }
}

#[derive(Default)]
pub(super) struct RunState {
    pub(super) config: Option<EventRunConfig>,
    payload_validators: BTreeMap<String, Result<jsonschema::Validator, String>>,
    trigger_bytes: Option<Vec<u8>>,
    pub(super) staged: Vec<AttemptControl>,
    pub(super) next_position: u64,
}

/// Holds the active run's trigger, publishable schemas, and staged controls
/// for one session's `/events/` directory.
#[derive(Default)]
pub(crate) struct EventsView {
    state: Arc<Mutex<RunState>>,
}

impl EventsView {
    /// Returns the `/mailbox/` directory that stages into this view's turn.
    pub(crate) fn mailbox(&self) -> super::mailbox::MailboxView {
        super::mailbox::MailboxView::new(Arc::clone(&self.state))
    }

    /// Installs a fresh run configuration and clears any previously staged
    /// controls so each turn starts clean.
    pub(crate) fn begin_run(&self, config: EventRunConfig) -> io::Result<()> {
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
        let payload_validators = config
            .publishable
            .iter()
            .filter_map(|(event_type, schema)| {
                let schema = schema.as_ref()?;
                let compiled = jsonschema::validator_for(&Value::Object(schema.clone()))
                    .map_err(|error| error.to_string());
                Some((event_type.clone(), compiled))
            })
            .collect();
        let mut state = self.state.lock().map_err(super::poison)?;
        state.trigger_bytes = Some(crate::documents::line(&trigger_doc));
        state.config = Some(config);
        state.payload_validators = payload_validators;
        state.staged.clear();
        state.next_position = 0;
        Ok(())
    }

    /// Drains and returns all staged controls for atomic commit on turn success.
    pub(crate) fn take_staged(&self) -> io::Result<Vec<AttemptControl>> {
        let mut state = self.state.lock().map_err(super::poison)?;
        let staged = std::mem::take(&mut state.staged);
        state.config = None;
        state.payload_validators.clear();
        Ok(staged)
    }

    /// Drops any staged controls when a turn fails, cancels, or conflicts.
    pub(crate) fn clear_staged(&self) -> io::Result<()> {
        let mut state = self.state.lock().map_err(super::poison)?;
        state.staged.clear();
        state.config = None;
        state.payload_validators.clear();
        Ok(())
    }

    /// Returns the synchronous [`Action`]s backing `/events/{publish,wait,cancel}`.
    pub(crate) fn actions(&self) -> Vec<(ActionId, Arc<dyn Action>)> {
        [
            EventsAction::new(
                EventsOp::Publish,
                "Stage a downstream event for atomic publication on turn completion.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["type", "payload"],
                    "properties": {
                        "type": { "type": "string", "minLength": 1, "description": "Declared publishable event type" },
                        "payload": { "type": "object", "description": "Event payload JSON object" },
                        "at": { "type": "string", "description": "Optional RFC 3339 scheduled delivery timestamp" }
                    }
                }),
                Arc::clone(&self.state),
            ),
            EventsAction::new(
                EventsOp::Wait,
                "Stage a wait subscription for a matching downstream event.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "type": { "type": "string", "minLength": 1, "description": "Event type to wait for; use this or --any/--all" },
                        "any": { "type": "array", "items": { "type": "object" }, "description": "Arms to wait on at once, as a JSON array of {\"type\": ..., \"where\": {...}, \"fields\": {...}}; the session resumes when one arm has an event" },
                        "all": { "type": "array", "items": { "type": "object" }, "description": "Arms as for --any; the session resumes once every arm has an event, or at the deadline with what arrived" },
                        "fields": { "type": "object", "description": "Optional field-equality filter JSON object" },
                        "where": { "type": "object", "description": "Optional payload filter JSON object, as in a subscription's where: dotted paths to a value, a list of alternatives, or one of {\"not\": ...}, {\"exists\": true}, {\"glob\": \"...\"}, {\"prefix\": \"...\"}, {\"contains\": \"...\"}" },
                        "mail": { "type": "boolean", "description": "Wait until a standing watch holds mail; see /mailbox/help. Inside --any or --all, use the arm {\"mail\": true}" },
                        "deadline": { "type": "string", "description": "Optional RFC 3339 wait deadline" }
                    }
                }),
                Arc::clone(&self.state),
            ),
            EventsAction::new(
                EventsOp::Cancel,
                "Stage cancellation of a pending wait or delayed publication handle.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["handle"],
                    "properties": {
                        "handle": { "type": "string", "minLength": 1, "description": "Pending wait or publication handle" },
                        "reason": { "type": "string", "description": "Optional cancellation reason" }
                    }
                }),
                Arc::clone(&self.state),
            ),
        ]
        .into_iter()
        .map(|action| (action.spec.id.clone(), Arc::new(action) as Arc<dyn Action>))
        .collect()
    }
}

#[derive(Clone, Copy)]
enum EventsOp {
    Publish,
    Wait,
    Cancel,
}

impl EventsOp {
    const fn name(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Wait => "wait",
            Self::Cancel => "cancel",
        }
    }
}

struct EventsAction {
    op: EventsOp,
    spec: ActionSpec,
    validator: CompiledSchema,
    state: Arc<Mutex<RunState>>,
}

impl EventsAction {
    fn new(
        op: EventsOp,
        description: &'static str,
        input_schema: Value,
        state: Arc<Mutex<RunState>>,
    ) -> Self {
        let name = op.name();
        let id = ActionId::new("events", name).expect("valid static events action id");
        let validator = CompiledSchema::new(&input_schema);
        Self {
            op,
            spec: ActionSpec {
                schema_version: ACTION_SPEC_VERSION,
                id,
                description: description.to_owned(),
                input_schema,
                command_path: Some(format!("/events/{name}")),
                permission: None,
                synchronous: true,
            },
            validator,
            state,
        }
    }
}

impl Action for EventsAction {
    fn spec(&self) -> ActionSpec {
        self.spec.clone()
    }

    fn invoke(&self, _key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        if let Err(error) = self.validator.validate(&input) {
            return Ok(ActionOutcome::Refused(error));
        }
        let Value::Object(object) = input else {
            return Ok(ActionOutcome::Refused(ActionError::validation(
                "expected a JSON object input",
                None,
            )));
        };
        let result = match self.op {
            EventsOp::Publish => stage_publish(&self.state, &object),
            EventsOp::Wait => stage_wait(&self.state, &object),
            EventsOp::Cancel => stage_cancel(&self.state, &object),
        }?;
        Ok(match result {
            Ok(value) => ActionOutcome::Sync(value),
            Err(error) => ActionOutcome::Refused(error),
        })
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
            ("help".to_owned(), Entry::File(Arc::from(HELP.as_bytes()))),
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
                stub_entry(&ActionId::new("events", "publish").expect("valid id")),
            ),
            (
                "wait".to_owned(),
                stub_entry(&ActionId::new("events", "wait").expect("valid id")),
            ),
            (
                "cancel".to_owned(),
                stub_entry(&ActionId::new("events", "cancel").expect("valid id")),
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

struct TriggerView {
    state: Arc<Mutex<RunState>>,
}

impl View for TriggerView {
    fn read(&self) -> io::Result<Vec<u8>> {
        let state = self.state.lock().map_err(super::poison)?;
        match &state.trigger_bytes {
            Some(bytes) => Ok(bytes.clone()),
            None => Ok(crate::documents::line(&json!({"status": "none"}))),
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
        Ok(Some(Entry::File(Arc::from(bytes))))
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
                    Entry::File(Arc::from(schema_document(schema.as_ref()))),
                )
            })
            .collect())
    }
}

fn schema_document(schema: Option<&Map<String, Value>>) -> Vec<u8> {
    match schema {
        Some(object) => crate::documents::line(&Value::Object(object.clone())),
        None => crate::documents::line(&json!({})),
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
                    arms,
                    mode,
                    deadline,
                    position,
                } => {
                    let first = arms.first();
                    let mut line = json!({
                        "kind": "wait",
                        "handle": handle,
                        "type": first.map(WaitArm::event_type),
                        "fields": first.map(WaitArm::fields),
                        "deadline": deadline,
                        "position": position,
                    });
                    if let Some(filter) = first.map(WaitArm::filter)
                        && !filter.is_empty()
                    {
                        line["where"] = Value::Object(filter.clone());
                    }
                    if arms.len() > 1 || *mode == WaitMode::All {
                        line["mode"] = json!(mode.as_str());
                        line["arms"] = json!(arms);
                    }
                    line
                }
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
                AttemptControl::Watch {
                    handle,
                    arm,
                    position,
                } => {
                    let mut line = json!({
                        "kind": "watch",
                        "handle": handle,
                        "type": arm.event_type(),
                        "fields": arm.fields(),
                        "position": position,
                    });
                    if !arm.filter().is_empty() {
                        line["where"] = Value::Object(arm.filter().clone());
                    }
                    line
                }
                AttemptControl::Unwatch { handle, position } => json!({
                    "kind": "unwatch",
                    "handle": handle,
                    "position": position,
                }),
                AttemptControl::Ack {
                    event_ids,
                    through,
                    position,
                } => json!({
                    "kind": "ack",
                    "ids": event_ids,
                    "through": through,
                    "position": position,
                }),
            };
            bytes.extend_from_slice(&crate::documents::line(&line));
        }
        Ok(bytes)
    }
}

fn stage_publish(
    state: &Arc<Mutex<RunState>>,
    object: &Map<String, Value>,
) -> io::Result<Result<Value, ActionError>> {
    let event_type = match required_string(object, "type") {
        Ok(value) => value,
        Err(error) => return Ok(Err(error)),
    };
    let payload = match object.get("payload") {
        Some(Value::Object(payload)) => payload.clone(),
        Some(_) => {
            return Ok(Err(ActionError::validation(
                "publish payload must be a JSON object",
                Some("payload".to_owned()),
            )));
        }
        None => Map::new(),
    };
    let at = match optional_rfc3339(object, "at") {
        Ok(value) => value,
        Err(error) => return Ok(Err(error)),
    };
    let mut state = state.lock().map_err(super::poison)?;
    let Some(config) = state.config.as_ref() else {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            "no active agent run is staging events in this session",
        )));
    };
    if !config.allow_publish {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            "delegated child sessions cannot publish events directly; return results to the parent session",
        )));
    }
    if !config.publishable.contains_key(&event_type) {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            format!(
                "agent {:?} is not declared to publish event {:?}",
                config.agent_slug, event_type
            ),
        )));
    }
    if let Some(compiled) = state.payload_validators.get(&event_type)
        && let Err(error) = validate_payload_schema(&event_type, compiled, &payload)
    {
        return Ok(Err(error));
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
    Ok(Ok(json!({
        "staged": true,
        "kind": "publish",
        "handle": handle,
        "type": event_type,
        "position": position,
    })))
}

fn stage_wait(
    state: &Arc<Mutex<RunState>>,
    object: &Map<String, Value>,
) -> io::Result<Result<Value, ActionError>> {
    let deadline = match optional_rfc3339(object, "deadline") {
        Ok(value) => value,
        Err(error) => return Ok(Err(error)),
    };
    let mut state = state.lock().map_err(super::poison)?;
    let Some(config) = state.config.as_ref() else {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            "no active agent run is staging events in this session",
        )));
    };
    let children = Children {
        resolver: config.children.as_ref(),
        input_cursor: config.trigger.cursor.unwrap_or(0),
    };
    let watching = || super::mailbox::watching(&state);
    let (arms, mode) = match wait_arms(object, &children, &watching)? {
        Ok(arms) => arms,
        Err(error) => return Ok(Err(error)),
    };
    // A session holds one wait. A second one would fail the whole turn when
    // it commits, so it is refused here, where the agent can still fix it.
    if state
        .staged
        .iter()
        .any(|control| matches!(control, AttemptControl::Wait { .. }))
    {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            "this turn already staged a wait; a session holds one, so cancel it with \
             /events/cancel or list every arm in one /events/wait --any or --all",
        )));
    }
    let queue_item_id = config.queue_item_id.clone();
    let position = state.next_position;
    state.next_position = state
        .next_position
        .checked_add(1)
        .ok_or_else(|| io::Error::other("staged event position overflow"))?;
    let handle = wait_handle(&queue_item_id, position).as_str().to_owned();
    let mut staged = json!({
        "staged": true,
        "kind": "wait",
        "handle": handle,
        "type": arms[0].event_type(),
        "position": position,
    });
    if arms.len() > 1 || mode == WaitMode::All {
        staged["mode"] = json!(mode.as_str());
        staged["arms"] = json!(arms.len());
    }
    state.staged.push(AttemptControl::wait_set(
        handle, arms, mode, deadline, position,
    ));
    Ok(Ok(staged))
}

/// How many arms one wait may list.
const MAX_WAIT_ARMS: usize = 16;

/// One arm for every child a turn that took its input at `input_cursor` has
/// not heard from: those still working, and those joined since it began.
pub(crate) fn arms_for_children(children: &[ChildState], input_cursor: u64) -> Vec<WaitArm> {
    children
        .iter()
        .filter(|child| child.pending || child.joined_cursor.is_some_and(|at| at > input_cursor))
        .map(|child| child_arm(child, input_cursor))
        .collect()
}

/// What a wait needs to turn a child's name into an arm.
struct Children<'a> {
    resolver: Option<&'a ChildResolver>,
    /// Where the turn took its input: a child joined before it is one the
    /// turn already knows about.
    input_cursor: u64,
}

impl Children<'_> {
    fn list(&self) -> Result<Vec<ChildState>, ActionError> {
        let Some(resolver) = self.resolver else {
            return Err(ActionError::new(
                ActionErrorCode::Refused,
                "this session cannot look up its children",
            ));
        };
        (resolver.0)().map_err(|error| {
            ActionError::new(
                ActionErrorCode::Refused,
                format!("cannot read this session's children: {error}"),
            )
        })
    }

    /// The arm for the child called `wanted`, by name or session id.
    fn named(&self, wanted: &str) -> Result<WaitArm, ActionError> {
        let wanted = wanted.trim_start_matches("/sessions/");
        self.list()?
            .iter()
            .find(|child| child.name.as_deref() == Some(wanted) || child.session_id == wanted)
            .map(|child| child_arm(child, self.input_cursor))
            .ok_or_else(|| {
                ActionError::validation(
                    format!("this session has no child {wanted:?}; list /sessions to see them"),
                    Some("child".to_owned()),
                )
            })
    }

    /// One arm for every child the turn has not heard from.
    fn all(&self) -> Result<Vec<WaitArm>, ActionError> {
        let arms = arms_for_children(&self.list()?, self.input_cursor);
        if arms.is_empty() {
            return Err(ActionError::new(
                ActionErrorCode::Refused,
                "no child of this session is still working; their results are under \
                 /sessions/<name>/turns/N/answer",
            ));
        }
        Ok(arms)
    }
}

/// Reads what a wait listens for: one arm from `type`, `where` and `fields`,
/// or the arms listed under `any` or `all`. A listed arm is an event, a
/// child session, or every child still working.
/// Reads the arms and mode of a wait. `watching` says whether the session
/// holds a standing watch, without which a wait on the mailbox never ends.
fn wait_arms(
    object: &Map<String, Value>,
    children: &Children<'_>,
    watching: &dyn Fn() -> io::Result<bool>,
) -> io::Result<Result<(Vec<WaitArm>, WaitMode), ActionError>> {
    let mail = object.get("mail").and_then(Value::as_bool).unwrap_or(false);
    let mailbox_arm = |field: &str| -> io::Result<Result<WaitArm, ActionError>> {
        Ok(if watching()? {
            Ok(WaitArm::mailbox())
        } else {
            Err(ActionError::validation(
                "nothing is watched, so no mail can arrive; add a watch first with \
                 /mailbox/watch",
                Some(field.to_owned()),
            ))
        })
    };
    if mail {
        if let Some(other) = ["type", "where", "fields", "any", "all"]
            .into_iter()
            .find(|key| object.contains_key(*key))
        {
            return Ok(Err(ActionError::validation(
                format!(
                    "--mail waits on the mailbox alone; to combine it with --{other}, put \
                     {{\"mail\": true}} among the arms of --any or --all"
                ),
                Some("mail".to_owned()),
            )));
        }
        return Ok(mailbox_arm("mail")?.map(|arm| (vec![arm], WaitMode::Any)));
    }
    Ok(listed_wait_arms(object, children, &mailbox_arm))
}

fn listed_wait_arms(
    object: &Map<String, Value>,
    children: &Children<'_>,
    mailbox_arm: &dyn Fn(&str) -> io::Result<Result<WaitArm, ActionError>>,
) -> Result<(Vec<WaitArm>, WaitMode), ActionError> {
    let listed = match (object.get("any"), object.get("all")) {
        (Some(_any), Some(_all)) => {
            return Err(ActionError::validation(
                "a wait takes --any or --all, not both",
                Some("all".to_owned()),
            ));
        }
        (Some(arms), None) => Some(("any", WaitMode::Any, arms)),
        (None, Some(arms)) => Some(("all", WaitMode::All, arms)),
        (None, None) => None,
    };
    let Some((flag, mode, listed)) = listed else {
        return Ok((vec![wait_arm(object, "type")?], WaitMode::Any));
    };
    for single in ["type", "where", "fields"] {
        if object.contains_key(single) {
            return Err(ActionError::validation(
                format!(
                    "--{single} describes a wait on one event; put it inside the --{flag} arms"
                ),
                Some(single.to_owned()),
            ));
        }
    }
    let Some(listed) = listed.as_array() else {
        return Err(ActionError::validation(
            format!("--{flag} takes a JSON array of arms"),
            Some(flag.to_owned()),
        ));
    };
    let located = |index: usize, error: ActionError| ActionError {
        message: format!("arm {index}: {}", error.message),
        field: Some(flag.to_owned()),
        ..error
    };
    let mut arms = Vec::with_capacity(listed.len());
    for (index, arm) in listed.iter().enumerate() {
        let Some(arm) = arm.as_object() else {
            return Err(ActionError::validation(
                format!("arm {index} must be a JSON object"),
                Some(flag.to_owned()),
            ));
        };
        let keys: Vec<&str> = arm.keys().map(String::as_str).collect();
        match (keys.as_slice(), arm.get("child"), arm.get("children")) {
            (["child"], Some(Value::String(child)), _) => {
                arms.push(
                    children
                        .named(child)
                        .map_err(|error| located(index, error))?,
                );
            }
            (["children"], _, Some(Value::String(which))) if which == "all" => {
                arms.extend(children.all().map_err(|error| located(index, error))?);
            }
            (["mail"], _, _) if arm.get("mail") == Some(&Value::Bool(true)) => {
                if arms.iter().any(WaitArm::is_mailbox) {
                    return Err(located(
                        index,
                        ActionError::validation("the mailbox is one arm; list it once", None),
                    ));
                }
                let arm = mailbox_arm(flag).map_err(|error| {
                    ActionError::new(ActionErrorCode::Refused, error.to_string())
                })?;
                arms.push(arm.map_err(|error| located(index, error))?);
            }
            _ => {
                if let Some(unknown) = keys
                    .iter()
                    .find(|key| !["type", "where", "fields"].contains(key))
                {
                    return Err(ActionError::validation(
                        format!(
                            "arm {index} has an unknown key {unknown:?}; an arm is an event \
                             (type, where, fields), {{\"child\": \"<name>\"}}, \
                             {{\"children\": \"all\"}} or {{\"mail\": true}}"
                        ),
                        Some(flag.to_owned()),
                    ));
                }
                arms.push(wait_arm(arm, "type").map_err(|error| located(index, error))?);
            }
        }
    }
    if arms.is_empty() || arms.len() > MAX_WAIT_ARMS {
        return Err(ActionError::validation(
            format!("a wait takes between 1 and {MAX_WAIT_ARMS} arms"),
            Some(flag.to_owned()),
        ));
    }
    Ok((arms, mode))
}

/// Reads one arm: an event type under `type_key`, with an optional `where`
/// clause and optional exact `fields`.
pub(super) fn wait_arm(
    object: &Map<String, Value>,
    type_key: &str,
) -> Result<WaitArm, ActionError> {
    let event_type = required_string(object, type_key)?;
    if event_type == ansi_dispatch::MAILBOX_ARM {
        return Err(ActionError::validation(
            format!("{event_type} is not an event type; wait on the mailbox with --mail"),
            Some(type_key.to_owned()),
        ));
    }
    let fields = match object.get("fields") {
        Some(Value::Object(fields)) => fields.clone(),
        Some(_) => {
            return Err(ActionError::validation(
                "wait fields must be a JSON object",
                Some("fields".to_owned()),
            ));
        }
        None => Map::new(),
    };
    let filter = match object.get("where") {
        Some(Value::Object(filter)) => filter.clone(),
        Some(_) => {
            return Err(ActionError::validation(
                "wait where must be a JSON object",
                Some("where".to_owned()),
            ));
        }
        None => Map::new(),
    };
    // Checked here so a clause that could never match fails the command
    // instead of the turn's commit.
    if let Err(error) = ansi_dispatch::validate_payload_filter(&filter) {
        return Err(ActionError::validation(
            error.to_string(),
            Some("where".to_owned()),
        ));
    }
    Ok(WaitArm::new(event_type, fields, filter))
}

fn stage_cancel(
    state: &Arc<Mutex<RunState>>,
    object: &Map<String, Value>,
) -> io::Result<Result<Value, ActionError>> {
    let handle = match required_string(object, "handle") {
        Ok(value) => value,
        Err(error) => return Ok(Err(error)),
    };
    let reason = match object.get("reason") {
        Some(Value::String(reason)) if !reason.trim().is_empty() => Some(reason.clone()),
        Some(Value::Null) | None => None,
        Some(_) => {
            return Ok(Err(ActionError::validation(
                "cancel reason must be a non-empty string",
                Some("reason".to_owned()),
            )));
        }
    };
    if handle.starts_with("watch_") {
        return Ok(Err(ActionError::validation(
            "a standing watch is removed with /mailbox/unwatch --id <handle>",
            Some("handle".to_owned()),
        )));
    }
    let mut state = state.lock().map_err(super::poison)?;
    let Some(config) = state.config.as_ref() else {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            "no active agent run is staging events in this session",
        )));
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
    Ok(Ok(json!({
        "staged": true,
        "kind": "cancel",
        "handle": handle,
        "position": position,
    })))
}

fn required_string(object: &Map<String, Value>, field: &str) -> Result<String, ActionError> {
    match object.get(field) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        _ => Err(ActionError::validation(
            format!("{field} must be a non-empty string"),
            Some(field.to_owned()),
        )),
    }
}

fn optional_rfc3339(
    object: &Map<String, Value>,
    field: &str,
) -> Result<Option<String>, ActionError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            text.parse::<jiff::Timestamp>().map_err(|error| {
                ActionError::validation(
                    format!("{field} must be an RFC 3339 timestamp: {error}"),
                    Some(field.to_owned()),
                )
            })?;
            Ok(Some(text.clone()))
        }
        Some(_) => Err(ActionError::validation(
            format!("{field} must be an RFC 3339 timestamp string"),
            Some(field.to_owned()),
        )),
    }
}

fn validate_payload_schema(
    event_type: &str,
    validator: &Result<jsonschema::Validator, String>,
    payload: &Map<String, Value>,
) -> Result<(), ActionError> {
    let validator = validator.as_ref().map_err(|error| {
        ActionError::validation(
            format!("event {event_type:?} has an invalid schema: {error}"),
            Some("payload".to_owned()),
        )
    })?;
    let instance = Value::Object(payload.clone());
    let errors: Vec<String> = validator
        .iter_errors(&instance)
        .map(|error| error.to_string())
        .collect();
    if !errors.is_empty() {
        return Err(ActionError::validation(
            format!(
                "payload for event {event_type:?} failed schema validation: {}",
                errors.join("; ")
            ),
            Some("payload".to_owned()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod child_arm_tests {
    use super::*;

    fn child(name: &str, pending: bool, joined_cursor: Option<u64>) -> ChildState {
        ChildState {
            session_id: format!("session-{name}"),
            name: Some(name.to_owned()),
            pending,
            joined_cursor,
        }
    }

    /// A turn that took its input at cursor 10, with a child still working,
    /// one that finished since, and one that finished before the turn began.
    fn arms(input: Value) -> Result<(Vec<WaitArm>, WaitMode), ActionError> {
        let resolver = ChildResolver::new(|| {
            Ok(vec![
                child("trainer", true, None),
                child("evaluator", false, Some(14)),
                child("scout", false, Some(6)),
            ])
        });
        let children = Children {
            resolver: Some(&resolver),
            input_cursor: 10,
        };
        wait_arms(input.as_object().unwrap(), &children, &|| Ok(true)).unwrap()
    }

    fn joined(name: &str) -> WaitArm {
        WaitArm::new(
            CHILD_JOINED,
            Map::from_iter([("session_id".to_owned(), json!(format!("session-{name}")))]),
            Map::new(),
        )
    }

    #[test]
    fn every_child_the_turn_has_not_heard_from_becomes_an_arm() {
        let (arms, mode) =
            arms(json!({"all": [{"children": "all"}, {"type": "docs.ack"}]})).unwrap();
        assert_eq!(mode, WaitMode::All);
        assert_eq!(
            arms,
            [
                joined("trainer"),
                joined("evaluator"),
                WaitArm::new("docs.ack", Map::new(), Map::new()),
            ]
        );
    }

    #[test]
    fn a_child_is_named_by_name_path_or_session() {
        for name in ["trainer", "/sessions/trainer", "session-trainer"] {
            let (arms, mode) = arms(json!({"any": [{"child": name}]})).unwrap();
            assert_eq!((arms, mode), (vec![joined("trainer")], WaitMode::Any));
        }
    }

    #[test]
    fn a_child_that_finished_before_the_turn_satisfies_its_arm_at_once() {
        let (arms, _mode) = arms(json!({"any": [{"child": "scout"}]})).unwrap();
        // The arm listens from just before the join it is waiting for.
        assert_eq!(arms, [joined("scout").listening_from(5)]);
        // A child that finished during the turn is found from where the
        // wait listens, like any other mail.
        let (arms, _mode) = arms_of("evaluator");
        assert_eq!(arms, [joined("evaluator")]);
    }

    fn arms_of(name: &str) -> (Vec<WaitArm>, WaitMode) {
        arms(json!({"any": [{"child": name}]})).unwrap()
    }

    #[test]
    fn a_wait_on_children_says_when_there_is_nobody_to_wait_for() {
        let error = arms(json!({"any": [{"child": "nobody"}]})).unwrap_err();
        assert!(
            error.message.contains("has no child \"nobody\""),
            "{}",
            error.message
        );
        let error = arms(json!({"any": [{"children": "some"}]})).unwrap_err();
        assert!(
            error.message.contains("unknown key \"children\""),
            "{}",
            error.message
        );

        let resolver = ChildResolver::new(|| Ok(vec![child("scout", false, Some(6))]));
        let children = Children {
            resolver: Some(&resolver),
            input_cursor: 10,
        };
        let input = json!({"all": [{"children": "all"}]});
        let error = wait_arms(input.as_object().unwrap(), &children, &|| Ok(true))
            .unwrap()
            .unwrap_err();
        assert!(
            error
                .message
                .contains("no child of this session is still working")
        );

        let children = Children {
            resolver: None,
            input_cursor: 10,
        };
        let error = wait_arms(input.as_object().unwrap(), &children, &|| Ok(true))
            .unwrap()
            .unwrap_err();
        assert!(error.message.contains("cannot look up its children"));
    }
}
