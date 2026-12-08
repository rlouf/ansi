//! Exposes a session's mailbox at `/mailbox/` inside its 9P namespace.
//!
//! A standing watch keeps what matches it as mail, whether or not the session
//! is waiting. `/mailbox/pending` lists that mail and `/mailbox/<id>` holds
//! one message; reading consumes nothing. `/mailbox/watch`,
//! `/mailbox/unwatch` and `/mailbox/ack` are staged with the turn's other
//! proposals and committed with it, so a turn that fails leaves the mailbox
//! as it found it. A running turn sees the mailbox as its own staged changes
//! will leave it.

use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Mutex};

use ansi_dispatch::{AttemptControl, MAX_WATCHES, MailMessage, Watch, wait_handle};
use ansi_ninep::{
    ACTION_SPEC_VERSION, Action, ActionError, ActionErrorCode, ActionId, ActionOutcome, ActionSpec,
    CompiledSchema, Entry, Listing, View,
};
use serde_json::{Map, Value, json};

use super::events::{RunState, wait_arm};
use crate::namespace::actions::stub_entry;

const HELP: &str = "ANSI mailbox (/mailbox)\n\n\
A standing watch keeps every event that matches it as mail, while you work and while you wait.\n\
Read /mailbox/pending for the mail you have not consumed, oldest first: id, type, source, age.\n\
Read /mailbox/<id> for one message. Reading consumes nothing.\n\
Read /mailbox/watches for your standing watches.\n\
The [meter] footer says `mail N` when mail is pending.\n\n\
Executable commands (committed only when this turn succeeds; run with --help):\n\
  /mailbox/watch --type <event_type> [--where '{...}'] [--fields '{...}']\n\
      Keep matching events as mail from now on. A watch outlives a wait; it lasts until you remove it.\n\
  /mailbox/unwatch --id <watch_handle>\n\
  /mailbox/ack --id <event_id>\n\
      Consume one message. Use --through <event_id> to consume a message and every earlier one.\n\n\
To park until mail arrives, end the turn on /events/wait --mail, or put {\"mail\": true}\n\
among the arms of --any or --all. The next turn gets the messages and they leave the mailbox.\n";

/// How many messages a turn is shown at a time: `/mailbox/pending` and the
/// directory list this many, and the footer counts up to it. A mailbox is
/// read no further than this, so a backlog nobody consumes stays cheap.
const LISTED: usize = 50;

/// Reads a session's watches and mail from the journal for a running turn.
///
/// The arguments are the watches the turn has staged, the handles of the
/// ones it has staged for removal, and how many messages to read at most.
#[derive(Clone)]
pub(crate) struct MailReader(Arc<MailRead>);

type MailRead = dyn Fn(&[Watch], &[String], usize) -> io::Result<MailSnapshot> + Send + Sync;

impl MailReader {
    pub(crate) fn new(
        read: impl Fn(&[Watch], &[String], usize) -> io::Result<MailSnapshot> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(read))
    }
}

impl std::fmt::Debug for MailReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("MailReader")
    }
}

/// A session's journaled watches and the mail they and the staged ones hold.
#[derive(Clone, Debug, Default)]
pub(crate) struct MailSnapshot {
    /// The watches the journal holds for the session.
    pub watches: Vec<Watch>,
    /// The mail, oldest first, up to the number a turn is shown.
    pub messages: Vec<MailMessage>,
    /// Whether the session holds more mail than `messages` lists.
    pub more: bool,
}

/// Reads the snapshot a [`MailReader`] returns from the journal.
pub(crate) fn read_mail(
    dispatch: &ansi_dispatch::Dispatch,
    session: &str,
    staged: &[Watch],
    removed: &[String],
    limit: usize,
) -> io::Result<MailSnapshot> {
    let session = session
        .parse::<ansi_dispatch::SessionId>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let (messages, more) = dispatch
        .mailbox(&session, staged, removed, limit)
        .map_err(io::Error::other)?;
    Ok(MailSnapshot {
        watches: dispatch.list_watches(&session).map_err(io::Error::other)?,
        messages,
        more,
    })
}

/// The mailbox as the running turn sees it: the journal's, with the turn's
/// staged watches, removals and acknowledgements applied.
pub(super) struct Mailbox {
    /// Watches in force: journaled and not staged for removal, then staged.
    pub(super) watches: Vec<(Watch, bool)>,
    /// Mail not consumed, oldest first, up to the number a turn is shown.
    pub(super) messages: Vec<MailMessage>,
    /// Whether the session holds more mail than `messages` lists.
    pub(super) more: bool,
}

/// Reads the running turn's mailbox, or `None` when no turn is running or
/// the run has no journal to read.
pub(super) fn mailbox(state: &Arc<Mutex<RunState>>) -> io::Result<Option<Mailbox>> {
    let (reader, staged, removed, acked, through) = {
        let state = state.lock().map_err(super::poison)?;
        let Some(config) = state.config.as_ref() else {
            return Ok(None);
        };
        let Some(reader) = config.mail.clone() else {
            return Ok(None);
        };
        let session = config
            .session_id
            .parse::<ansi_dispatch::SessionId>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let input_cursor = config.trigger.cursor.unwrap_or(0);
        let mut staged = Vec::new();
        let mut removed = Vec::new();
        let mut acked = BTreeSet::new();
        let mut through = None;
        for control in &state.staged {
            match control {
                AttemptControl::Watch { handle, arm, .. } => staged.push(Watch::staged(
                    handle.clone(),
                    config.agent_slug.clone(),
                    session.clone(),
                    arm,
                    input_cursor,
                )),
                AttemptControl::Unwatch { handle, .. } => removed.push(handle.clone()),
                AttemptControl::Ack {
                    event_ids,
                    through: staged_through,
                    ..
                } => {
                    acked.extend(event_ids.iter().cloned());
                    if staged_through.is_some() {
                        through.clone_from(staged_through);
                    }
                }
                AttemptControl::Publish { .. }
                | AttemptControl::Wait { .. }
                | AttemptControl::Cancel { .. } => {}
            }
        }
        (reader, staged, removed, acked, through)
    };
    // What the turn acknowledged is hidden from its view. Those messages are
    // among the oldest, so when they hide part of what was read and there is
    // more, the read is repeated that much further to fill the view.
    let unread = |snapshot: &MailSnapshot| -> Vec<MailMessage> {
        let limit = through.as_ref().and_then(|through| {
            snapshot
                .messages
                .iter()
                .find(|message| &message.event().id == through)
                .and_then(|message| message.event().cursor)
        });
        snapshot
            .messages
            .iter()
            .filter(|message| !acked.contains(&message.event().id))
            .filter(|message| match (limit, message.event().cursor) {
                (Some(limit), Some(cursor)) => cursor > limit,
                _ => true,
            })
            .cloned()
            .collect()
    };
    let mut snapshot = (reader.0)(&staged, &removed, LISTED)?;
    let mut messages = unread(&snapshot);
    let hidden = snapshot.messages.len() - messages.len();
    if snapshot.more && hidden > 0 {
        snapshot = (reader.0)(&staged, &removed, LISTED + hidden)?;
        messages = unread(&snapshot);
    }
    let more = snapshot.more;
    let watches = snapshot
        .watches
        .into_iter()
        .filter(|watch| !removed.iter().any(|handle| handle == watch.handle()))
        .map(|watch| (watch, false))
        .chain(staged.into_iter().map(|watch| (watch, true)))
        .collect();
    Ok(Some(Mailbox {
        watches,
        messages,
        more,
    }))
}

/// Serves one session's `/mailbox/` directory over the run state it shares
/// with `/events/`.
pub(crate) struct MailboxView {
    state: Arc<Mutex<RunState>>,
}

impl MailboxView {
    pub(super) fn new(state: Arc<Mutex<RunState>>) -> Self {
        Self { state }
    }

    /// What the usage meter says about the running turn's mail: `mail 3`,
    /// or `mail 50+` when there is more than a turn is shown. `None` when
    /// there is no mail, no turn is running, or it cannot read its mail.
    pub(crate) fn note(&self) -> io::Result<Option<String>> {
        Ok(
            mailbox(&self.state)?.and_then(|held| match (held.messages.len(), held.more) {
                (0, false) => None,
                (shown, false) => Some(format!("mail {shown}")),
                (shown, true) => Some(format!("mail {shown}+")),
            }),
        )
    }

    /// Returns the synchronous [`Action`]s backing `/mailbox/{watch,unwatch,ack}`.
    pub(crate) fn actions(&self) -> Vec<(ActionId, Arc<dyn Action>)> {
        [
            MailboxAction::new(
                MailboxOp::Watch,
                "Stage a standing watch: matching events are kept as mail until the watch is removed.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["type"],
                    "properties": {
                        "type": { "type": "string", "minLength": 1, "description": "Event type to keep as mail" },
                        "fields": { "type": "object", "description": "Optional field-equality filter JSON object" },
                        "where": { "type": "object", "description": "Optional payload filter JSON object, as for /events/wait --where" }
                    }
                }),
                Arc::clone(&self.state),
            ),
            MailboxAction::new(
                MailboxOp::Unwatch,
                "Stage the removal of a standing watch.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id"],
                    "properties": {
                        "id": { "type": "string", "minLength": 1, "description": "Watch handle, as listed in /mailbox/watches" }
                    }
                }),
                Arc::clone(&self.state),
            ),
            MailboxAction::new(
                MailboxOp::Ack,
                "Stage the consumption of mailbox messages.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "id": { "type": "string", "minLength": 1, "description": "Event id of one message to consume" },
                        "through": { "type": "string", "minLength": 1, "description": "Event id of a message to consume together with every earlier one" }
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
enum MailboxOp {
    Watch,
    Unwatch,
    Ack,
}

impl MailboxOp {
    const fn name(self) -> &'static str {
        match self {
            Self::Watch => "watch",
            Self::Unwatch => "unwatch",
            Self::Ack => "ack",
        }
    }
}

struct MailboxAction {
    op: MailboxOp,
    spec: ActionSpec,
    validator: CompiledSchema,
    state: Arc<Mutex<RunState>>,
}

impl MailboxAction {
    fn new(
        op: MailboxOp,
        description: &'static str,
        input_schema: Value,
        state: Arc<Mutex<RunState>>,
    ) -> Self {
        let name = op.name();
        let id = ActionId::new("mailbox", name).expect("valid static mailbox action id");
        let validator = CompiledSchema::new(&input_schema);
        Self {
            op,
            spec: ActionSpec {
                schema_version: ACTION_SPEC_VERSION,
                id,
                description: description.to_owned(),
                input_schema,
                command_path: Some(format!("/mailbox/{name}")),
                permission: None,
                synchronous: true,
            },
            validator,
            state,
        }
    }
}

impl Action for MailboxAction {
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
            MailboxOp::Watch => stage_watch(&self.state, &object),
            MailboxOp::Unwatch => stage_unwatch(&self.state, &object),
            MailboxOp::Ack => stage_ack(&self.state, &object),
        }?;
        Ok(match result {
            Ok(value) => ActionOutcome::Sync(value),
            Err(error) => ActionOutcome::Refused(error),
        })
    }
}

fn no_run() -> ActionError {
    ActionError::new(
        ActionErrorCode::Refused,
        "no active agent run can read or change the mailbox in this session",
    )
}

fn stage_watch(
    state: &Arc<Mutex<RunState>>,
    object: &Map<String, Value>,
) -> io::Result<Result<Value, ActionError>> {
    let arm = match wait_arm(object, "type") {
        Ok(arm) => arm,
        Err(error) => return Ok(Err(error)),
    };
    if arm.event_type().starts_with("runtime.") {
        return Ok(Err(ActionError::validation(
            "runtime events cannot be watched",
            Some("type".to_owned()),
        )));
    }
    let Some(held) = mailbox(state)? else {
        return Ok(Err(no_run()));
    };
    if let Some((same, _staged)) = held.watches.iter().find(|(watch, _staged)| {
        watch.event_type() == arm.event_type()
            && watch.fields() == arm.fields()
            && watch.filter() == arm.filter()
    }) {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            format!("watch {} already keeps these events", same.handle()),
        )));
    }
    if held.watches.len() >= MAX_WATCHES {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            format!(
                "a session holds at most {MAX_WATCHES} watches; remove one with /mailbox/unwatch"
            ),
        )));
    }
    let mut state = state.lock().map_err(super::poison)?;
    let Some(config) = state.config.as_ref() else {
        return Ok(Err(no_run()));
    };
    let queue_item_id = config.queue_item_id.clone();
    let position = state.next_position;
    state.next_position = state
        .next_position
        .checked_add(1)
        .ok_or_else(|| io::Error::other("staged event position overflow"))?;
    let handle = watch_handle(&queue_item_id, position);
    let staged = json!({
        "staged": true,
        "kind": "watch",
        "handle": handle,
        "type": arm.event_type(),
        "position": position,
    });
    state
        .staged
        .push(AttemptControl::watch(handle, arm, position));
    Ok(Ok(staged))
}

/// Derives the retry-stable handle of the watch a turn staged at `position`.
fn watch_handle(queue_item_id: &ansi_dispatch::QueueItemId, position: u64) -> String {
    let wait = wait_handle(queue_item_id, position);
    format!("watch_{}", wait.as_str().trim_start_matches("wait_"))
}

fn stage_unwatch(
    state: &Arc<Mutex<RunState>>,
    object: &Map<String, Value>,
) -> io::Result<Result<Value, ActionError>> {
    let Some(Value::String(handle)) = object.get("id") else {
        return Ok(Err(ActionError::validation(
            "id must be a watch handle",
            Some("id".to_owned()),
        )));
    };
    let Some(held) = mailbox(state)? else {
        return Ok(Err(no_run()));
    };
    let Some((_watch, staged_here)) = held
        .watches
        .iter()
        .find(|(watch, _staged)| watch.handle() == handle)
    else {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            format!("no watch {handle}; read /mailbox/watches"),
        )));
    };
    let mut state = state.lock().map_err(super::poison)?;
    // A watch staged by this turn was never journaled: it is dropped, and
    // nothing is left to commit.
    if *staged_here {
        state.staged.retain(|control| {
            !matches!(control, AttemptControl::Watch { handle: staged, .. } if staged == handle)
        });
        return Ok(Ok(json!({
            "staged": true,
            "kind": "unwatch",
            "handle": handle,
        })));
    }
    let position = state.next_position;
    state.next_position = state
        .next_position
        .checked_add(1)
        .ok_or_else(|| io::Error::other("staged event position overflow"))?;
    state
        .staged
        .push(AttemptControl::unwatch(handle.clone(), position));
    Ok(Ok(json!({
        "staged": true,
        "kind": "unwatch",
        "handle": handle,
        "position": position,
    })))
}

fn stage_ack(
    shared: &Arc<Mutex<RunState>>,
    object: &Map<String, Value>,
) -> io::Result<Result<Value, ActionError>> {
    let named = |field: &str| match object.get(field) {
        Some(Value::String(id)) => Some(id.clone()),
        _ => None,
    };
    let (id, through) = (named("id"), named("through"));
    let Some(acked) = id.as_ref().or(through.as_ref()) else {
        return Ok(Err(ActionError::validation(
            "name a message with --id, or with --through to consume every earlier one too",
            Some("id".to_owned()),
        )));
    };
    if id.is_some() && through.is_some() {
        return Ok(Err(ActionError::validation(
            "an acknowledgement takes --id or --through, not both",
            Some("through".to_owned()),
        )));
    }
    let Some(held) = mailbox(shared)? else {
        return Ok(Err(no_run()));
    };
    if !held
        .messages
        .iter()
        .any(|message| &message.event().id == acked)
    {
        return Ok(Err(ActionError::new(
            ActionErrorCode::Refused,
            format!("no pending message {acked}; read /mailbox/pending"),
        )));
    }
    let mut state = shared.lock().map_err(super::poison)?;
    // One acknowledgement is committed for the turn; each command adds to it.
    let existing = state.staged.iter_mut().find_map(|control| match control {
        AttemptControl::Ack {
            event_ids,
            through,
            position,
        } => Some((event_ids, through, *position)),
        _ => None,
    });
    let position = match existing {
        Some((event_ids, staged_through, position)) => {
            if let Some(id) = &id {
                event_ids.push(id.clone());
            }
            if through.is_some() {
                *staged_through = through.clone();
            }
            position
        }
        None => {
            let position = state.next_position;
            state.next_position = state
                .next_position
                .checked_add(1)
                .ok_or_else(|| io::Error::other("staged event position overflow"))?;
            state.staged.push(AttemptControl::ack(
                id.clone().into_iter().collect(),
                through.clone(),
                position,
            ));
            position
        }
    };
    drop(state);
    // What is left once this turn's acknowledgements are applied.
    let remaining = mailbox(shared)?.map_or(0, |held| held.messages.len());
    Ok(Ok(json!({
        "staged": true,
        "kind": "ack",
        "id": id,
        "through": through,
        "pending": remaining,
        "position": position,
    })))
}

impl Listing for MailboxView {
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        for (known, entry) in self.fixed() {
            if known == name {
                return Ok(Some(entry));
            }
        }
        let Some(held) = mailbox(&self.state)? else {
            return Ok(None);
        };
        Ok(held
            .messages
            .iter()
            .find(|message| message.event().id == name)
            .map(message_entry))
    }

    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let mut entries = self.fixed();
        if let Some(held) = mailbox(&self.state)? {
            entries.extend(
                held.messages
                    .iter()
                    .filter(|message| file_name(&message.event().id))
                    .take(LISTED)
                    .map(|message| (message.event().id.clone(), message_entry(message))),
            );
        }
        Ok(entries)
    }
}

impl MailboxView {
    fn fixed(&self) -> Vec<(String, Entry)> {
        let stub = |name: &str| {
            (
                name.to_owned(),
                stub_entry(&ActionId::new("mailbox", name).expect("valid id")),
            )
        };
        vec![
            ("help".to_owned(), Entry::File(Arc::from(HELP.as_bytes()))),
            (
                "pending".to_owned(),
                Entry::View(Arc::new(PendingMail {
                    state: Arc::clone(&self.state),
                })),
            ),
            (
                "watches".to_owned(),
                Entry::View(Arc::new(Watches {
                    state: Arc::clone(&self.state),
                })),
            ),
            stub("watch"),
            stub("unwatch"),
            stub("ack"),
        ]
    }
}

/// Whether an event id can name a file in the directory.
fn file_name(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && id != "." && id != ".."
}

fn message_entry(message: &MailMessage) -> Entry {
    let event = message.event();
    let document = json!({
        "id": event.id,
        "type": event.event_type,
        "source": event.source,
        "payload": event.payload,
        "caused_by": event.caused_by,
        "timestamp_ms": event.timestamp_ms,
        "watches": message.watches(),
    });
    Entry::File(Arc::from(crate::documents::line(&document)))
}

struct PendingMail {
    state: Arc<Mutex<RunState>>,
}

impl View for PendingMail {
    fn read(&self) -> io::Result<Vec<u8>> {
        let Some(held) = mailbox(&self.state)? else {
            return Ok(Vec::new());
        };
        let now = jiff::Timestamp::now().as_millisecond();
        let mut text = String::new();
        for message in &held.messages {
            let event = message.event();
            text.push_str(&format!(
                "{}  {}  from {}  {} ago\n",
                event.id,
                event.event_type,
                event.source,
                age(now.saturating_sub(event.timestamp_ms)),
            ));
        }
        if held.more {
            text.push_str("... and more; acknowledge some to see them\n");
        }
        Ok(text.into_bytes())
    }
}

/// Renders an age in the largest unit that keeps it a small number.
fn age(milliseconds: i64) -> String {
    let seconds = milliseconds.max(0) / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

struct Watches {
    state: Arc<Mutex<RunState>>,
}

impl View for Watches {
    fn read(&self) -> io::Result<Vec<u8>> {
        let Some(held) = mailbox(&self.state)? else {
            return Ok(Vec::new());
        };
        let mut text = String::new();
        for (watch, staged) in &held.watches {
            text.push_str(&format!("{}  {}", watch.handle(), watch.event_type()));
            if !watch.fields().is_empty() {
                text.push_str(&format!(
                    "  fields {}",
                    Value::Object(watch.fields().clone())
                ));
            }
            if !watch.filter().is_empty() {
                text.push_str(&format!(
                    "  where {}",
                    Value::Object(watch.filter().clone())
                ));
            }
            if *staged {
                text.push_str("  (staged)");
            }
            text.push('\n');
        }
        Ok(text.into_bytes())
    }
}

/// Whether the running turn holds a watch, journaled or staged, so that a
/// wait on the mailbox can ever be satisfied.
pub(super) fn watching(state: &RunState) -> io::Result<bool> {
    let Some(config) = state.config.as_ref() else {
        return Ok(false);
    };
    let staged = state
        .staged
        .iter()
        .any(|control| matches!(control, AttemptControl::Watch { .. }));
    if staged {
        return Ok(true);
    }
    let Some(reader) = &config.mail else {
        return Ok(false);
    };
    let removed: Vec<String> = state
        .staged
        .iter()
        .filter_map(|control| match control {
            AttemptControl::Unwatch { handle, .. } => Some(handle.clone()),
            _ => None,
        })
        .collect();
    let snapshot = (reader.0)(&[], &removed, 0)?;
    Ok(snapshot
        .watches
        .iter()
        .any(|watch| !removed.iter().any(|handle| handle == watch.handle())))
}
