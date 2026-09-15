//! How an interactive session reaches its runtime: always over ipc-v0.
//!
//! The runtime may run in another process or inside this one behind a
//! [`LocalServer`](super::LocalServer); the host cannot tell and does not
//! need to. Writes are requests, and every journal read inside a query
//! becomes an `ansi.journal.read` request, so this process never opens the
//! store.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::Path;
use std::str::FromStr;

use super::journal_read::{JournalClient, JournalRead};
use super::projection::{
    MODEL_CALL_EVENT, TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT, TOOL_STARTED_EVENT,
    TURN_FAILED_EVENT,
};
use crate::interpreter::SkillSummary;
use ansi_agent::{CapabilityId, Observation};
use ansi_dispatch::{DispatchError, QueueItemId};
use ansi_journal::Event;
use serde_json::{Map, Value, json};

use crate::host::RuntimeError;
use crate::host::remote::{EventPush, IpcClient, ProgressPush, RemoteError};

/// What a running turn reports back while it runs, whether it was observed
/// live or read back from the journal.
pub enum TurnProgress {
    /// A runner observation: streamed text, a tool call starting or finishing.
    Observation(Observation),
    /// A complete assistant message the journal recorded.
    Message(String),
    /// A new attempt at the turn began.
    AttemptStarted {
        /// The attempt's ordinal, starting at one.
        attempt: usize,
    },
    /// The turn was aborted.
    Failed(String),
}

/// The runtime's attempt-started event, which names the queue item it serves.
const ATTEMPT_STARTED_EVENT: &str = "runtime.attempt.started";

/// Reads the progress a committed event carries for the turn with
/// `queue_item_id`, in the same vocabulary the runner reports live.
fn progress_from_event(event: &Event, queue_item_id: &str) -> Vec<TurnProgress> {
    let payload = &event.payload;
    let string = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or_default();
    let object = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let capability_id = payload
        .get("capability_id")
        .and_then(Value::as_str)
        .and_then(|id| id.parse::<CapabilityId>().ok());
    let name = || {
        let name = string("name");
        if name.is_empty() { "tool" } else { name }.to_owned()
    };
    match event.event_type.as_str() {
        MODEL_CALL_EVENT => {
            let content = string("content");
            if content.is_empty() {
                Vec::new()
            } else {
                vec![TurnProgress::Message(content.to_owned())]
            }
        }
        TOOL_STARTED_EVENT => vec![TurnProgress::Observation(Observation::ToolCallStarted {
            name: name(),
            capability_id,
            input: object("input"),
        })],
        TOOL_COMPLETED_EVENT | TOOL_FAILED_EVENT => {
            vec![TurnProgress::Observation(Observation::ToolCallFinished {
                name: name(),
                capability_id,
                status: if event.event_type == TOOL_COMPLETED_EVENT {
                    "completed".to_owned()
                } else {
                    "failed".to_owned()
                },
                result: object("result"),
            })]
        }
        TURN_FAILED_EVENT => {
            let reason = string("reason");
            let reason = if reason.is_empty() { "aborted" } else { reason };
            vec![TurnProgress::Failed(format!("turn aborted: {reason}"))]
        }
        ATTEMPT_STARTED_EVENT if string("queue_item_id") == queue_item_id => {
            let attempt = payload
                .get("attempt_number")
                .and_then(Value::as_u64)
                .and_then(|number| usize::try_from(number).ok())
                .unwrap_or(1);
            vec![TurnProgress::AttemptStarted { attempt }]
        }
        _other => Vec::new(),
    }
}

/// One submitted turn, as the backend identifies it.
pub struct SubmittedTurn {
    /// The queue item the turn became.
    pub queue_item_id: QueueItemId,
    /// The run id the message requested; the attempt may mint another.
    pub run_id: String,
}

/// The connection to the runtime that runs a session's turns.
pub struct Backend {
    client: IpcClient,
    instance_id: String,
    local: bool,
    subscribed: RefCell<Option<String>>,
}

/// Reports a backend failure.
#[derive(Debug)]
pub struct BackendError(String);

impl std::fmt::Display for BackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for BackendError {}

impl From<RuntimeError> for BackendError {
    fn from(error: RuntimeError) -> Self {
        Self(error.to_string())
    }
}

impl From<DispatchError> for BackendError {
    fn from(error: DispatchError) -> Self {
        Self(error.to_string())
    }
}

impl From<RemoteError> for BackendError {
    fn from(error: RemoteError) -> Self {
        Self(error.to_string())
    }
}

impl Backend {
    /// Attaches to the server at `socket`; every journal read goes through it.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the socket refuses the connection.
    pub fn attach(socket: &Path) -> Result<Self, BackendError> {
        let client = IpcClient::connect(socket)?;
        Ok(Self::over(client))
    }

    /// Keeps metadata capture from waiting as long as an interactive client.
    pub(crate) fn attach_with_timeout(
        socket: &Path,
        timeout: std::time::Duration,
    ) -> Result<Self, BackendError> {
        let client = IpcClient::connect_with_timeout(socket, timeout)?;
        Ok(Self::over(client))
    }

    fn over(client: IpcClient) -> Self {
        let instance_id = client.instance_id().unwrap_or("unknown").to_owned();
        Self {
            client,
            instance_id,
            local: false,
            subscribed: RefCell::new(None),
        }
    }

    /// Follows `session` on this connection, so its events and observations
    /// are pushed here and nothing else is. Repeating the same session is free.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the server refuses the subscription.
    pub fn subscribe(&self, session: &str) -> Result<(), BackendError> {
        if self.subscribed.borrow().as_deref() == Some(session) {
            return Ok(());
        }
        self.client.subscribe(session)?;
        *self.subscribed.borrow_mut() = Some(session.to_owned());
        Ok(())
    }

    /// Records that this process started the server it is attached to.
    pub(crate) fn mark_local(&mut self) {
        self.local = true;
    }

    /// Runs one read against the journal; every read inside `query` is a
    /// request to the server.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the server is unavailable or refuses a read.
    pub fn query<T>(
        &self,
        query: impl FnOnce(&dyn JournalRead) -> Result<T, DispatchError>,
    ) -> Result<T, BackendError> {
        Ok(query(&JournalClient::new(&self.client))?)
    }

    /// Loads a retained revision from the server, with the skills at its
    /// project root when `with_skills` is set, so the frontend needs neither
    /// the archive nor the workspace on its own disk.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the server does not retain the revision.
    pub fn fetch_revision(
        &self,
        revision_id: &str,
        with_skills: bool,
    ) -> Result<(super::ProjectRevision, Vec<SkillSummary>, Vec<String>), BackendError> {
        let mut params = Map::new();
        params.insert(
            "revision_id".to_owned(),
            Value::String(revision_id.to_owned()),
        );
        params.insert("skills".to_owned(), Value::Bool(with_skills));
        let result = self.client.request("ansi.project.revision", params)?;
        let decode = |field: &str| {
            result
                .get(field)
                .cloned()
                .ok_or_else(|| BackendError(format!("the server returned no {field}")))
        };
        let revision = serde_json::from_value(decode("revision")?)
            .map_err(|error| BackendError(format!("the server's revision is invalid: {error}")))?;
        let skills = serde_json::from_value(decode("skills")?)
            .map_err(|error| BackendError(format!("the server's skills are invalid: {error}")))?;
        let diagnostics = serde_json::from_value(decode("diagnostics")?).map_err(|error| {
            BackendError(format!("the server's diagnostics are invalid: {error}"))
        })?;
        Ok((revision, skills, diagnostics))
    }

    /// Retains `revision` on the server so turns can pin it.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the server rejects the revision.
    pub fn record_revision(&self, revision: &super::ProjectRevision) -> Result<(), BackendError> {
        let mut params = Map::new();
        params.insert(
            "revision".to_owned(),
            serde_json::to_value(revision).map_err(|error| BackendError(error.to_string()))?,
        );
        self.client.request("ansi.project.record", params)?;
        Ok(())
    }

    /// Queues one user message as a turn on `session`, run as `agent`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the message is rejected.
    pub fn submit_turn(
        &self,
        message: &str,
        agent: &ansi_manifest::AgentSpec,
        session: &str,
        revision_id: &str,
        context: &super::InvocationContext,
        frontend: &str,
    ) -> Result<SubmittedTurn, BackendError> {
        if !context.cwd().is_absolute() {
            return Err(BackendError("invocation cwd must be absolute".to_owned()));
        }
        let context =
            serde_json::to_value(context).map_err(|error| BackendError(error.to_string()))?;
        let Value::Object(mut context) = context else {
            return Err(BackendError(
                "invocation context must be an object".to_owned(),
            ));
        };
        context.insert("frontend_id".into(), Value::String(frontend.into()));
        self.subscribe(session)?;
        let started = !JournalClient::new(&self.client)
            .session_queue_items(session)?
            .is_empty();
        let mut params = Map::new();
        params.insert("message".to_owned(), Value::String(message.to_owned()));
        params.insert("context".to_owned(), Value::Object(context));
        params.insert(
            "revision_id".to_owned(),
            Value::String(revision_id.to_owned()),
        );
        params.insert("session_id".to_owned(), Value::String(session.to_owned()));
        let method = if started {
            "session.send"
        } else {
            params.insert("agent".to_owned(), Value::String(agent.slug.clone()));
            "session.start"
        };
        let result = self.client.request(method, params)?;
        let queue_item_id = result
            .get("queue_item_id")
            .and_then(Value::as_str)
            .ok_or_else(|| BackendError("the server returned no queue item".to_owned()))?;
        let run_id = result
            .get("run_id")
            .and_then(Value::as_str)
            .ok_or_else(|| BackendError("the server returned no run id".to_owned()))?;
        Ok(SubmittedTurn {
            queue_item_id: parse_id(queue_item_id)?,
            run_id: run_id.to_owned(),
        })
    }

    /// Asks the runtime to stop one turn.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the cancellation is rejected.
    pub fn cancel_turn(&self, turn: &SubmittedTurn, session: &str) -> Result<(), BackendError> {
        let params = json!({
            "run_id": turn.run_id,
            "session_id": session,
            "reason": "cancelled by the user",
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        self.client.request("session.cancel", params)?;
        Ok(())
    }

    /// Appends one session fact: a fork marker, a captured shell, an interrupted call.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the append is rejected.
    pub fn append(&self, event: Event) -> Result<(), BackendError> {
        let params = json!({
            "type": event.event_type,
            "payload": event.payload,
            "idempotency_key": event.idempotency_key,
            "caused_by": event.caused_by,
            "session_id": event.session_id,
            "run_id": event.run_id,
            "turn_id": event.turn_id,
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        self.client.request("events.publish", params)?;
        Ok(())
    }

    /// Returns a progress source for a turn this connection is about to
    /// submit. The server pushes every observation the run reports, so
    /// nothing the turn produces is missed.
    #[must_use]
    pub fn progress(&self) -> ProgressSource {
        ProgressSource::live()
    }

    /// Drains what `turn` reported since the last call.
    ///
    /// A live source follows the run's observations as the server pushes
    /// them. A replaying source first reads the durable events the turn
    /// already committed, then continues from the server's event
    /// notifications, attributing events to the turn by run id, learning
    /// retried runs from the attempt events that name its queue item, and
    /// translating each event into the same progress a live run reports.
    ///
    /// Pushes are not guaranteed to arrive: when either stream reports a
    /// gap, a live source becomes a replaying one from the last cursor it
    /// saw, and a replaying source rereads from there, so nothing the turn
    /// committed is missed. Progress shown just before the gap may repeat.
    pub fn poll_progress(
        &self,
        source: &mut ProgressSource,
        turn: &SubmittedTurn,
    ) -> Vec<TurnProgress> {
        let (observations, progress_gap) = contiguous_progress(self.client.drain_progress());
        let (pushed, event_gap) = contiguous_events(self.client.drain_events());
        let gap = progress_gap || event_gap;
        if source.live {
            for event in &pushed {
                if let Some(cursor) = event.cursor {
                    source.seen_cursor = source.seen_cursor.max(cursor);
                }
            }
            let progress = observations
                .into_iter()
                .filter(|update| update.queue_item_id == turn.queue_item_id.as_str())
                .map(|update| TurnProgress::Observation(update.observation))
                .collect();
            if gap {
                source.live = false;
                source.replay_after = Some(source.seen_cursor);
            }
            return progress;
        }
        if gap && source.replay_after.is_none() {
            source.replay_after = Some(source.seen_cursor);
        }
        source.runs.insert(turn.run_id.clone());
        let mut events = Vec::new();
        if let Some(mut after) = source.replay_after {
            let journal = JournalClient::new(&self.client);
            if source.session.is_none() {
                let Ok(Some(item)) = journal.queue_item(&turn.queue_item_id) else {
                    return Vec::new();
                };
                let Some(session) = item.session_id() else {
                    return Vec::new();
                };
                source.session = Some(session.as_str().to_owned());
                after = after.max(item.input_cursor());
                source.replay_after = Some(after);
            }
            match super::observation::read_events(&journal, source.session.as_deref(), after) {
                Ok(batch) if !batch.events.is_empty() => {
                    source.replay_after = Some(batch.next);
                    events.extend(batch.events);
                }
                Ok(_caught_up) => source.replay_after = None,
                Err(_unavailable) => {}
            }
        }
        if source.replay_after.is_none() {
            events.extend(pushed);
        }
        let mut progress = Vec::new();
        for event in events {
            if let Some(cursor) = event.cursor {
                if cursor <= source.seen_cursor {
                    continue;
                }
                source.seen_cursor = cursor;
            }
            if event.payload.get("queue_item_id").and_then(Value::as_str)
                == Some(turn.queue_item_id.as_str())
                && let Some(run) = &event.run_id
            {
                source.runs.insert(run.clone());
            }
            if source
                .session
                .as_deref()
                .is_some_and(|session| event.session_id.as_deref() != Some(session))
            {
                continue;
            }
            if event
                .run_id
                .as_ref()
                .is_some_and(|run| source.runs.contains(run))
            {
                progress.extend(progress_from_event(&event, turn.queue_item_id.as_str()));
            }
        }
        progress
    }

    /// Closes the connection; the runtime keeps running.
    ///
    /// # Errors
    ///
    /// This never fails today; the signature leaves room for a graceful detach.
    pub fn shutdown(self) -> Result<(), BackendError> {
        drop(self.client);
        Ok(())
    }

    /// Describes the backend for the prompt header.
    #[must_use]
    pub fn describe(&self) -> String {
        if self.local {
            "local".to_owned()
        } else {
            format!("attached to {}", self.instance_id)
        }
    }
}

/// Where a turn's progress comes from: the server's live observations for
/// a turn this connection submitted, or its event notifications, preceded
/// by a replay of what the turn already committed, for a turn joined later.
pub struct ProgressSource {
    live: bool,
    replay_after: Option<u64>,
    seen_cursor: u64,
    session: Option<String>,
    runs: BTreeSet<String>,
}

impl ProgressSource {
    /// Follows a turn submitted by this connection: notifications only.
    #[must_use]
    pub fn live() -> Self {
        Self {
            live: true,
            replay_after: None,
            seen_cursor: 0,
            session: None,
            runs: BTreeSet::new(),
        }
    }

    /// Follows a turn that may already have progressed: replays its durable
    /// events from the turn’s input cursor, then continues live.
    #[must_use]
    pub fn replay() -> Self {
        Self {
            live: false,
            replay_after: Some(0),
            ..Self::live()
        }
    }
}

/// Splits drained observations at the first gap: what arrived in order, and
/// whether anything after it was lost.
fn contiguous_progress(pushes: Vec<ProgressPush>) -> (Vec<super::AgentProgress>, bool) {
    let mut observations = Vec::new();
    for push in pushes {
        match push {
            ProgressPush::Observation(update) => observations.push(update),
            ProgressPush::Gap => return (observations, true),
        }
    }
    (observations, false)
}

/// Splits drained events at the first gap: what arrived in order, and
/// whether anything after it was lost.
fn contiguous_events(pushes: Vec<EventPush>) -> (Vec<Event>, bool) {
    let mut events = Vec::new();
    for push in pushes {
        match push {
            EventPush::Event(event) => events.push(event),
            EventPush::Gap { after_cursor: _ } => return (events, true),
        }
    }
    (events, false)
}

fn parse_id<T: FromStr>(text: &str) -> Result<T, BackendError>
where
    T::Err: std::fmt::Display,
{
    T::from_str(text).map_err(|error| BackendError(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(event_type: &str, payload: Value) -> Event {
        Event::from_draft(
            "evt-1",
            0,
            ansi_journal::DraftEvent {
                event_type: event_type.to_owned(),
                source: "test".to_owned(),
                payload: payload.as_object().cloned().unwrap_or_default(),
                idempotency_key: None,
                caused_by: None,
                session_id: None,
                run_id: None,
                turn_id: None,
            },
        )
    }

    #[test]
    fn journal_events_replay_as_the_progress_a_live_run_reports() {
        let started = progress_from_event(
            &event(
                TOOL_STARTED_EVENT,
                json!({"name": "bash", "capability_id": "ansi.bash", "input": {"command": "ls"}}),
            ),
            "q-1",
        );
        assert!(matches!(
            started.as_slice(),
            [TurnProgress::Observation(Observation::ToolCallStarted { name, input, .. })]
                if name == "bash" && input["command"] == "ls"
        ));
        let finished = progress_from_event(
            &event(
                TOOL_FAILED_EVENT,
                json!({"name": "bash", "result": {"ok": false}}),
            ),
            "q-1",
        );
        assert!(matches!(
            finished.as_slice(),
            [TurnProgress::Observation(Observation::ToolCallFinished { status, .. })]
                if status == "failed"
        ));
        let message =
            progress_from_event(&event(MODEL_CALL_EVENT, json!({"content": "Done."})), "q-1");
        assert!(matches!(message.as_slice(), [TurnProgress::Message(text)] if text == "Done."));
        assert!(
            progress_from_event(&event(MODEL_CALL_EVENT, json!({"content": ""})), "q-1").is_empty()
        );
        let failed = progress_from_event(
            &event(TURN_FAILED_EVENT, json!({"reason": "budget"})),
            "q-1",
        );
        assert!(
            matches!(failed.as_slice(), [TurnProgress::Failed(text)] if text == "turn aborted: budget")
        );
    }

    #[test]
    fn attempt_starts_count_only_for_the_followed_queue_item() {
        let mine = progress_from_event(
            &event(
                ATTEMPT_STARTED_EVENT,
                json!({"queue_item_id": "q-1", "attempt_number": 2}),
            ),
            "q-1",
        );
        assert!(matches!(
            mine.as_slice(),
            [TurnProgress::AttemptStarted { attempt: 2 }]
        ));
        let other = progress_from_event(
            &event(
                ATTEMPT_STARTED_EVENT,
                json!({"queue_item_id": "q-2", "attempt_number": 2}),
            ),
            "q-1",
        );
        assert!(other.is_empty());
    }
}
