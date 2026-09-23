//! How an interactive session reaches its runtime: through the session's
//! own directory in the namespace, `/agents/self`, over 9P.
//!
//! The runtime may run in another process or inside this one behind a
//! [`LocalServer`](super::LocalServer); the host cannot tell and does not
//! need to. A turn is a line written to `ctl`; what a turn reports is read
//! from `events`, a file that grows while a follower thread reads it. What
//! is not about one session, journal reads, the session index, and the
//! revisions turns pin, goes through the files at the namespace's root.
//! This process never opens the store, and speaks no protocol but 9P.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::journal_read::JournalRead;
use super::projection::{
    MODEL_CALL_EVENT, TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT, TOOL_STARTED_EVENT,
    TURN_FAILED_EVENT,
};
pub use super::root_client::RootClient;
use crate::interpreter::SkillSummary;
use ansi_agent::{CapabilityId, Observation};
use ansi_dispatch::{DispatchError, QueueItemId};
use ansi_journal::Event;
use serde_json::Value;

use crate::host::session_request::{Message, SessionRequest};
use crate::host::{AgentProgress, RuntimeError};
use ansi_ninep::{Client, Interrupter};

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
const ATTEMPT_STARTED_EVENT: &str = ansi_dispatch::event_types::ATTEMPT_STARTED;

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

/// How long a finished turn's last lines are waited for before the follower
/// is given up as stuck.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The connection to the runtime that runs a session's turns.
pub struct Backend {
    /// The namespace socket, where a session is attached to by id and the
    /// root by no name.
    namespace: PathBuf,
    root: RootClient,
    instance_id: String,
    followed: RefCell<Option<Followed>>,
    /// The connection the last `ctl` line went over, kept for the next one
    /// to the same session.
    control: RefCell<Option<(String, Client)>>,
}

/// The session this backend follows: its `events` file, read from the
/// cursor current at subscription, so nothing a later turn reports is
/// missed and every turn's events arrive in order with its observations.
struct Followed {
    session: String,
    events: Follower<Line>,
}

/// One line of a session's `events` file.
#[allow(clippy::large_enum_variant)]
enum Line {
    /// A committed event, with its cursor.
    Event(Event),
    /// A transient observation of a running turn, interleaved in order.
    Observation(AgentProgress),
    /// The server dropped observations the reader was too slow for.
    Gap,
}

fn parse_line(line: &[u8]) -> Option<Line> {
    let value: Value = serde_json::from_slice(line).ok()?;
    if value.get("gap").and_then(Value::as_bool) == Some(true) {
        return Some(Line::Gap);
    }
    if value.get("observation").is_some() {
        return serde_json::from_value(value).ok().map(Line::Observation);
    }
    serde_json::from_value(value).ok().map(Line::Event)
}

/// A thread reading one growing file, delivering each complete line parsed.
/// Dropping it ends the connection, which returns the parked read.
struct Follower<T> {
    items: mpsc::Receiver<T>,
    interrupt: Interrupter,
}

impl<T> Drop for Follower<T> {
    fn drop(&mut self) {
        self.interrupt.interrupt();
    }
}

/// Follows `path` in `session`'s directory from `offset`. When `advance` is
/// set the offset moves by the bytes read, as a journal is read; otherwise
/// every read is at the same offset, as a transient file is.
fn follow<T: Send + 'static>(
    namespace: &Path,
    session: &str,
    path: &'static str,
    mut offset: u64,
    advance: bool,
    parse: impl Fn(&[u8]) -> Option<T> + Send + 'static,
) -> Result<Follower<T>, BackendError> {
    let mut client = Client::attach(namespace, session)?;
    let interrupt = client.interrupter()?;
    let fid = client.open_for_reading(path)?;
    let (sender, items) = mpsc::channel();
    thread::Builder::new()
        .name(format!(
            "ansi-follow-{}",
            path.rsplit('/').next().unwrap_or(path)
        ))
        .spawn(move || {
            let mut partial = Vec::new();
            loop {
                // An error is the connection closing under the parked read,
                // which is how a dropped follower ends this thread.
                let Ok(bytes) = client.read_fid_at(&fid, offset) else {
                    return;
                };
                if bytes.is_empty() {
                    return;
                }
                if advance {
                    offset += bytes.len() as u64;
                }
                partial.extend_from_slice(&bytes);
                while let Some(end) = partial.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = partial.drain(..=end).collect();
                    if let Some(item) = parse(&line)
                        && sender.send(item).is_err()
                    {
                        return;
                    }
                }
            }
        })?;
    Ok(Follower { items, interrupt })
}

/// Reports a backend failure: what went wrong, and the lower-level error it
/// came from when there was one.
#[derive(Debug)]
pub struct BackendError {
    message: String,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl BackendError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
        }
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for BackendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

/// Lets `?` carry a lower-level failure into the backend: its message
/// becomes the backend's, and the error itself stays as the source.
macro_rules! backend_error_from {
    ($($error:ty),* $(,)?) => {$(
        impl From<$error> for BackendError {
            fn from(error: $error) -> Self {
                Self {
                    message: error.to_string(),
                    source: Some(Box::new(error)),
                }
            }
        }
    )*};
}

backend_error_from!(
    RuntimeError,
    DispatchError,
    std::io::Error,
    serde_json::Error
);

impl Backend {
    /// Attaches to the runtime serving its namespace at `socket`; every read
    /// and write goes through it.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the socket refuses the connection.
    pub fn attach(socket: &Path) -> Result<Self, BackendError> {
        let namespace = socket.to_path_buf();
        let root = RootClient::attach(&namespace)?;
        let instance_id = root
            .read("status")?
            .get("instance_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        Ok(Self {
            namespace,
            root,
            instance_id,
            followed: RefCell::new(None),
            control: RefCell::new(None),
        })
    }

    /// Attaches as [`Backend::attach`] does, giving up on any one reply
    /// that takes longer than `timeout`.
    pub fn attach_with_timeout(socket: &Path, timeout: Duration) -> Result<Self, BackendError> {
        let namespace = socket.to_path_buf();
        let root = RootClient::attach_with_timeout(&namespace, timeout)?;
        let instance_id = root
            .read("status")?
            .get("instance_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        Ok(Self {
            namespace,
            root,
            instance_id,
            followed: RefCell::new(None),
            control: RefCell::new(None),
        })
    }

    /// An independent journal reader on its own connection, for a background
    /// observer that must not share the backend's.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the namespace refuses the connection.
    pub(crate) fn observer_journal(&self) -> Result<Box<dyn JournalRead + Send>, BackendError> {
        Ok(Box::new(RootClient::attach(&self.namespace)?))
    }

    /// Follows `session`: its `events` file is read from the current cursor
    /// on, so what a turn submitted after this reports is not missed.
    /// Repeating the same session is free.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the namespace refuses the attach.
    pub fn subscribe(&self, session: &str) -> Result<(), BackendError> {
        if self
            .followed
            .borrow()
            .as_ref()
            .is_some_and(|followed| followed.session == session)
        {
            return Ok(());
        }
        let latest =
            self.query(|journal| super::Projection::new(journal).latest_cursor(session))?;
        let events = follow(
            &self.namespace,
            session,
            "agents/self/events",
            latest,
            true,
            parse_line,
        )?;
        *self.followed.borrow_mut() = Some(Followed {
            session: session.to_owned(),
            events,
        });
        Ok(())
    }

    /// One line to the session's `ctl`, answered with the session's status.
    fn control(&self, session: &str, request: &SessionRequest) -> Result<Value, BackendError> {
        let record = Value::Object(request.to_ctl_line());
        let mut held = self.control.borrow_mut();
        if held
            .as_ref()
            .is_none_or(|(attached, _client)| attached != session)
        {
            *held = Some((
                session.to_owned(),
                Client::attach(&self.namespace, session)?,
            ));
        }
        let (_session, client) = held
            .as_mut()
            .expect("a control connection was just attached");
        let reply = match client.call("agents/self/ctl", format!("{record}\n").as_bytes()) {
            Ok(reply) => reply,
            Err(error) => {
                // A connection that failed is not trusted with the next line.
                *held = None;
                return Err(error.into());
            }
        };
        serde_json::from_slice(&reply)
            .map_err(|error| BackendError::new(format!("the session's reply is invalid: {error}")))
    }

    /// Every session the runtime records, one entry each, in one request:
    /// what a picker, a resume, or a lookup by name needs.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the index cannot be read.
    pub fn session_index(&self) -> Result<Vec<super::SessionIndexEntry>, BackendError> {
        self.root.session_index()
    }

    /// Runs one read against the journal. The reader is a client of the
    /// root's files, so every call the closure makes on it is one request
    /// to the server, and a projection that walks the journal costs a
    /// request per step: reach for a file that answers in one, such as
    /// [`session_index`](Self::session_index), before walking here.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the server is unavailable or refuses a read.
    pub fn query<T>(
        &self,
        query: impl FnOnce(&dyn JournalRead) -> Result<T, DispatchError>,
    ) -> Result<T, BackendError> {
        Ok(query(&self.root)?)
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
        if revision_id.is_empty() || revision_id.contains('/') {
            return Err(BackendError::new(format!(
                "invalid revision id {revision_id:?}"
            )));
        }
        let revision = self
            .root
            .read(&format!("project/revisions/{revision_id}/revision.json"))
            .map_err(|error| BackendError::new(format!("revision {revision_id}: {error}")))?;
        let revision = serde_json::from_value(revision).map_err(|error| {
            BackendError::new(format!("the server's revision is invalid: {error}"))
        })?;
        if !with_skills {
            return Ok((revision, Vec::new(), Vec::new()));
        }
        let catalog = self
            .root
            .read(&format!("project/revisions/{revision_id}/skills.json"))?;
        let decode = |field: &str| {
            catalog
                .get(field)
                .cloned()
                .ok_or_else(|| BackendError::new(format!("the server returned no {field}")))
        };
        let skills = serde_json::from_value(decode("skills")?).map_err(|error| {
            BackendError::new(format!("the server's skills are invalid: {error}"))
        })?;
        let diagnostics = serde_json::from_value(decode("diagnostics")?).map_err(|error| {
            BackendError::new(format!("the server's diagnostics are invalid: {error}"))
        })?;
        Ok((revision, skills, diagnostics))
    }

    /// Retains `revision` on the server so turns can pin it.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the server rejects the revision.
    pub fn record_revision(&self, revision: &super::ProjectRevision) -> Result<(), BackendError> {
        let revision = serde_json::to_value(revision)?;
        self.root.call("project/record", &revision)?;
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
            return Err(BackendError::new(
                "invocation cwd must be absolute".to_owned(),
            ));
        }
        let context = serde_json::to_value(context)?;
        let Value::Object(mut context) = context else {
            return Err(BackendError::new(
                "invocation context must be an object".to_owned(),
            ));
        };
        context.insert("frontend_id".into(), Value::String(frontend.into()));
        self.subscribe(session)?;
        // A first turn names the agent, revision, and context the session
        // runs as; the runtime inherits them for every later one.
        let status = self.control(
            session,
            &SessionRequest::Send(Message {
                id: session.to_owned(),
                text: message.to_owned(),
                agent: Some(agent.slug.clone()),
                revision_id: Some(revision_id.to_owned()),
                context: Some(context),
                key: None,
            }),
        )?;
        let queued = &status["queued"];
        let queue_item_id = queued
            .get("queue_item_id")
            .and_then(Value::as_str)
            .ok_or_else(|| BackendError::new("the session returned no queue item".to_owned()))?;
        let run_id = queued
            .get("run_id")
            .and_then(Value::as_str)
            .ok_or_else(|| BackendError::new("the session returned no run id".to_owned()))?;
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
        self.control(
            session,
            &SessionRequest::Cancel {
                id: session.to_owned(),
                run: Some(turn.run_id.clone()),
                reason: Some("cancelled by the user".to_owned()),
                cascade: false,
            },
        )?;
        Ok(())
    }

    /// Names the session, or clears its name with `None`. The runtime
    /// refuses a name another session carries.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the name is invalid or taken.
    pub fn rename(&self, session: &str, name: Option<&str>) -> Result<(), BackendError> {
        self.control(
            session,
            &SessionRequest::Name {
                id: session.to_owned(),
                name: name.map(str::to_owned),
            },
        )?;
        Ok(())
    }

    /// Forks the session at turn `number` and returns the new session's id.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the turn does not exist.
    pub fn fork(&self, session: &str, number: u64) -> Result<String, BackendError> {
        let reply = self.control(
            session,
            &SessionRequest::Fork {
                id: session.to_owned(),
                turn: number,
            },
        )?;
        reply
            .get("session")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| BackendError::new("the fork returned no session".to_owned()))
    }

    /// Binds a shell to the session in `workspace`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the runtime refuses the binding.
    pub fn bind_shell(&self, session: &str, workspace: &Path) -> Result<(), BackendError> {
        self.control(
            session,
            &SessionRequest::Bind {
                id: session.to_owned(),
                workspace: workspace.to_string_lossy().into_owned(),
            },
        )?;
        Ok(())
    }

    /// Records one state of a command the session's shell ran.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the record is invalid.
    pub fn record_command(
        &self,
        session: &str,
        record: &super::ShellCommandRecord,
    ) -> Result<(), BackendError> {
        self.control(
            session,
            &SessionRequest::Command {
                id: session.to_owned(),
                record: record.clone(),
            },
        )?;
        Ok(())
    }

    /// Returns a progress source for a turn this connection is about to
    /// submit: its observations as the run reports them.
    #[must_use]
    pub fn progress(&self) -> ProgressSource {
        ProgressSource::live()
    }

    /// Drains what `turn` reported since the last call.
    ///
    /// A live source reads the session's `events` file as followed since
    /// subscription and reports the run's observations from it. A replaying
    /// source opens the file at the turn's input cursor and translates each
    /// durable event into the same progress a live run reports, attributing
    /// events to the turn by run id and learning retried runs from the
    /// attempt events that name its queue item. Events are never lost: the
    /// journal is append-only and read in order. Observations can be, and
    /// when the file reports a gap a live source falls back to translating
    /// the events that follow, so nothing the turn committed is missed;
    /// progress shown just before the gap may repeat.
    pub fn poll_progress(
        &self,
        source: &mut ProgressSource,
        turn: &SubmittedTurn,
    ) -> Vec<TurnProgress> {
        let mut progress = Vec::new();
        let queue_item = turn.queue_item_id.as_str();
        if source.runs.is_empty() {
            source.runs.insert(turn.run_id.clone());
        }
        if source.mode == Mode::Replay && source.events.is_none() {
            let Ok(Some(item)) = self.query(|journal| journal.queue_item(&turn.queue_item_id))
            else {
                return progress;
            };
            let Some(session) = item.session_id() else {
                return progress;
            };
            match follow(
                &self.namespace,
                session.as_str(),
                "agents/self/events",
                item.input_cursor(),
                true,
                parse_line,
            ) {
                Ok(events) => {
                    source.events = Some(events);
                    source.session = Some(session.as_str().to_owned());
                }
                Err(_unavailable) => return progress,
            }
        }
        let followed = self.followed.borrow();
        let lines = match source.mode {
            Mode::Replay => source.events.as_ref().map(|events| &events.items),
            Mode::Live | Mode::Fallback => followed.as_ref().map(|followed| &followed.events.items),
        };
        let Some(lines) = lines else {
            return progress;
        };
        while let Ok(line) = lines.try_recv() {
            match line {
                Line::Observation(update) => {
                    if source.mode == Mode::Live && update.queue_item_id == queue_item {
                        progress.push(TurnProgress::Observation(update.observation));
                    }
                }
                Line::Gap => {
                    if source.mode == Mode::Live {
                        source.mode = Mode::Fallback;
                    }
                }
                Line::Event(event) => {
                    if let Some(cursor) = event.cursor {
                        if cursor <= source.seen_cursor {
                            continue;
                        }
                        source.seen_cursor = cursor;
                    }
                    if event.payload.get("queue_item_id").and_then(Value::as_str)
                        == Some(queue_item)
                        && let Some(run) = &event.run_id
                    {
                        source.runs.insert(run.clone());
                    }
                    if source.mode != Mode::Live
                        && event
                            .run_id
                            .as_ref()
                            .is_some_and(|run| source.runs.contains(run))
                    {
                        progress.extend(progress_from_event(&event, queue_item));
                    }
                }
            }
        }
        progress
    }

    /// Drains what `turn` still has to report once the journal says it has
    /// finished. The follower delivers a turn's observations before the
    /// event that ends it, so once it has reached the session's latest
    /// cursor nothing of the turn is still in flight; a follower that never
    /// gets there is given up after the settle timeout.
    pub fn settle(&self, source: &mut ProgressSource, turn: &SubmittedTurn) -> Vec<TurnProgress> {
        let session = match source.mode {
            Mode::Replay => source.session.clone(),
            Mode::Live | Mode::Fallback => self
                .followed
                .borrow()
                .as_ref()
                .map(|followed| followed.session.clone()),
        };
        let latest = session.and_then(|session| {
            self.query(|journal| super::Projection::new(journal).latest_cursor(&session))
                .ok()
        });
        let mut progress = self.poll_progress(source, turn);
        let Some(latest) = latest else {
            return progress;
        };
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        while source.seen_cursor < latest && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
            progress.extend(self.poll_progress(source, turn));
        }
        progress
    }

    /// Closes the connection; the runtime keeps running.
    ///
    /// # Errors
    ///
    /// This never fails today; the signature leaves room for a graceful detach.
    pub fn shutdown(self) -> Result<(), BackendError> {
        drop(self.followed);
        drop(self.root);
        Ok(())
    }

    /// The id the server reported at attach.
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }
}

/// Where a turn's progress comes from: the session's `events` file as
/// followed since subscription for a turn this connection submitted, or the
/// same file opened at the turn's input cursor for a turn joined later.
pub struct ProgressSource {
    mode: Mode,
    events: Option<Follower<Line>>,
    /// The session a replaying source opened its own follower on.
    session: Option<String>,
    seen_cursor: u64,
    runs: BTreeSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Observations, as the run reports them.
    Live,
    /// Observations were lost; the events that follow are translated instead.
    Fallback,
    /// Events from the turn's input cursor, translated.
    Replay,
}

impl ProgressSource {
    /// Follows a turn submitted by this connection: observations only.
    #[must_use]
    pub fn live() -> Self {
        Self {
            mode: Mode::Live,
            events: None,
            session: None,
            seen_cursor: 0,
            runs: BTreeSet::new(),
        }
    }

    /// Follows a turn that may already have progressed: its durable events
    /// from the turn's input cursor, translated into progress.
    #[must_use]
    pub fn replay() -> Self {
        Self {
            mode: Mode::Replay,
            ..Self::live()
        }
    }
}

fn parse_id<T: FromStr>(text: &str) -> Result<T, BackendError>
where
    T::Err: std::fmt::Display,
{
    T::from_str(text).map_err(|error| BackendError::new(error.to_string()))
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
