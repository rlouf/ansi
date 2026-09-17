//! Sessions as files: `/agents` in every session's namespace.
//!
//! Whoever is attached to a session's namespace, the model in its shell or a
//! frontend on the host, finds the session itself at `/agents/self` and its
//! children beside it, one directory each, all of one shape: `status`,
//! `messages`, `pending`, and `config.json` computed from the journal when
//! opened, `events` and `progress` that grow while they are read, and `ctl`
//! to steer. A child is created by writing a record to `/agents/new`.
//! `events` is the source the other files are projections of. The tree is rooted at whoever is looking, so a frontend
//! and the model use the same paths and no session id appears in one.
//! Writes go to the runtime actor through the same session-control actions
//! the CLI uses, so admission limits, lineage, and cancellation apply
//! unchanged; reads use a read-only connection and never wait on the actor.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ansi_dispatch::{Dispatch, QueueItemStatus};
use ansi_journal::Event;
use ansi_ninep::{Control, Entry, Listing, Reader, Stream, View, Wake};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use super::Projection;
use super::runtime::{AgentProgress, RuntimeError};
use super::runtime_services::{Delegation, delegations, session_status};

/// What the growing files are served from: the runtime's transient
/// observations, and the signal fired when a commit or an observation
/// arrives.
#[derive(Clone)]
pub(crate) struct Streams {
    pub(crate) wake: Wake,
    pub(crate) progress: broadcast::Sender<AgentProgress>,
}

/// Sends one session-control request to the runtime actor.
pub(crate) type SessionControl =
    Arc<dyn Fn(Map<String, Value>) -> Result<Value, RuntimeError> + Send + Sync>;
/// Appends one trusted event through the runtime actor.
pub(crate) type AppendEvent = Arc<dyn Fn(Event) -> Result<(), RuntimeError> + Send + Sync>;

const HELP: &str = "/agents holds this session at self and its children beside it, one \
directory per child, named by the child's name or session id.\n\n\
Create a child by writing one JSON line to /agents/new: {\"objective\":\"...\"} with an \
optional \"name\" and \"key\"; the reply is the child's path. The child starts on its \
objective at once and inherits this session's agent, revision, and workspace.\n\n\
Each directory, self included, offers status (its current state), config.json (how it \
was admitted), messages (its turns as JSON lines), pending (queued turns not yet \
running), events, progress, and ctl.\n\n\
events is the session's journal, one event per line with its cursor, and the source \
the other files are computed from. The offset of the first read is the cursor to \
start after, 0 for the beginning; read on from there and a read at the end waits \
for what comes next. While the file is open, what a running turn reports and the \
journal does not keep is interleaved in order as lines without a cursor, each an \
observation; a line {\"gap\":true} means some were missed. progress is those \
transient lines alone, from the moment the file is opened. \
Write {\"op\":\"send\",\"text\":\"...\"} to ctl to queue a follow-up, or {\"op\":\"cancel\"} \
to cancel its active turns; the reply is the session's status, and after a send its \
queued field names the turn's queue item and run. A session's first turn, sent to its \
own ctl, also names agent, revision_id, and context.\n";

/// The `/agents` directory of one session.
pub(crate) struct Agents {
    session: String,
    database: PathBuf,
    control: SessionControl,
    append: AppendEvent,
    streams: Streams,
    reader: Mutex<Option<Dispatch>>,
}

impl Agents {
    pub(crate) fn new(
        session: &str,
        database: PathBuf,
        control: SessionControl,
        append: AppendEvent,
        streams: Streams,
    ) -> Arc<Self> {
        Arc::new(Self {
            session: session.to_owned(),
            database,
            control,
            append,
            streams,
            reader: Mutex::new(None),
        })
    }

    /// Runs one read against this session's read-only connection.
    fn read<T>(&self, read: impl FnOnce(&Dispatch) -> io::Result<T>) -> io::Result<T> {
        let mut reader = self
            .reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reader.is_none() {
            *reader =
                Some(Dispatch::open_read_only_waiting(&self.database).map_err(io::Error::other)?);
        }
        read(reader.as_ref().expect("the reader was just opened"))
    }

    /// This session's children, with the name each is known by.
    fn children(&self, dispatch: &Dispatch) -> io::Result<Vec<(String, Delegation)>> {
        let names = Projection::new(dispatch)
            .session_names()
            .map_err(io::Error::other)?;
        let mut children = Vec::new();
        for child in delegations(dispatch).map_err(io::Error::other)? {
            if child.parent_session != self.session {
                continue;
            }
            let name = names
                .get(&child.session_id)
                .cloned()
                .unwrap_or_else(|| child.session_id.clone());
            children.push((name, child));
        }
        Ok(children)
    }

    fn child(&self, name: &str) -> io::Result<Option<Delegation>> {
        self.read(|dispatch| {
            Ok(self
                .children(dispatch)?
                .into_iter()
                .find(|(known, child)| known == name || child.session_id == name)
                .map(|(_name, child)| child))
        })
    }

    /// This session's own directory: how it was admitted, when it is itself
    /// a child, and otherwise only what the journal says of it.
    fn own(self: &Arc<Self>) -> io::Result<Entry> {
        let admitted = self.read(|dispatch| {
            Ok(delegations(dispatch)
                .map_err(io::Error::other)?
                .into_iter()
                .find(|child| child.session_id == self.session))
        })?;
        Ok(Entry::Directory(Arc::new(Agent {
            agents: Arc::clone(self),
            session: self.session.clone(),
            child: admitted,
        })))
    }

    /// Sends a request the runtime treats as the session acting for itself:
    /// the namespace is the session's own, so its origin is trusted the way a
    /// registered shell is, and the socket never accepts that origin.
    fn act(&self, mut params: Map<String, Value>) -> io::Result<Value> {
        params.insert("origin".to_owned(), json!("namespace"));
        (self.control)(params).map_err(io::Error::other)
    }

    fn directory(self: &Arc<Self>, child: Delegation) -> Entry {
        Entry::Directory(Arc::new(Agent {
            agents: Arc::clone(self),
            session: child.session_id.clone(),
            child: Some(child),
        }))
    }
}

/// The mounted `/agents` directory: a handle to [`Agents`] that its children
/// can hold.
struct AgentsListing(Arc<Agents>);

impl Listing for AgentsListing {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let agents = &self.0;
        let mut entries = vec![
            ("help".to_owned(), Entry::View(Arc::new(Help))),
            (
                "new".to_owned(),
                Entry::Control(Arc::new(New(Arc::clone(agents)))),
            ),
            ("self".to_owned(), agents.own()?),
        ];
        for (name, child) in agents.read(|dispatch| agents.children(dispatch))? {
            entries.push((name, agents.directory(child)));
        }
        Ok(entries)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let agents = &self.0;
        match name {
            "help" => Ok(Some(Entry::View(Arc::new(Help)))),
            "new" => Ok(Some(Entry::Control(Arc::new(New(Arc::clone(agents)))))),
            "self" => Ok(Some(agents.own()?)),
            other => Ok(agents.child(other)?.map(|child| agents.directory(child))),
        }
    }
}

struct Help;

impl View for Help {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(HELP.as_bytes().to_vec())
    }
}

/// `/agents/new`: admits a child of this session.
struct New(Arc<Agents>);

impl Control for New {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        let record: Value = serde_json::from_slice(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let objective = record
            .get("objective")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a creation record needs an objective",
                )
            })?;
        let name = record
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let key = record
            .get("key")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut params = Map::new();
        params.insert("action".to_owned(), json!("admit"));
        params.insert("key".to_owned(), json!(key));
        params.insert("objective".to_owned(), json!(objective));
        let (revision, agent, cwd) = self
            .0
            .read(|dispatch| parent_context(dispatch, &self.0.session))?;
        params.insert("parent".to_owned(), json!(self.0.session));
        params.insert("revision_id".to_owned(), json!(revision));
        params.insert("agent".to_owned(), json!(agent));
        params.insert("cwd".to_owned(), json!(cwd));
        let admitted = self.0.act(params)?;
        let id = admitted
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("admission returned no session id"))?
            .to_owned();
        if let Some(name) = &name {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_millis();
            let now = i64::try_from(now).map_err(io::Error::other)?;
            (self.0.append)(super::interactive::session_name_event(&id, Some(name), now))
                .map_err(io::Error::other)?;
        }
        Ok(format!("/agents/{}\n", name.unwrap_or(id)).into_bytes())
    }
}

/// The revision, agent, and working directory a child inherits: those of
/// the session's latest turn.
fn parent_context(dispatch: &Dispatch, session: &str) -> io::Result<(String, String, String)> {
    let projection = Projection::new(dispatch);
    let turns = projection.turns(session).map_err(io::Error::other)?;
    let turn = turns
        .last()
        .ok_or_else(|| io::Error::other("the session has no turn to inherit from"))?;
    let revision = turn
        .project_revision()
        .ok_or_else(|| io::Error::other("the session's turn has no pinned revision"))?
        .to_owned();
    let agent = turn.target_agent().to_owned();
    let event = dispatch
        .get_event(turn.event_id())
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("the session's request is missing"))?;
    let cwd = event
        .payload
        .get("context")
        .and_then(|context| context.get("cwd"))
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::other("the session's request names no working directory"))?
        .to_owned();
    Ok((revision, agent, cwd))
}

/// One session's directory: the session itself at `self`, or a child.
struct Agent {
    agents: Arc<Agents>,
    session: String,
    /// How the session was admitted, when it is a child.
    child: Option<Delegation>,
}

impl Listing for Agent {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok([
            "config.json",
            "status",
            "ctl",
            "messages",
            "pending",
            "events",
            "progress",
        ]
        .into_iter()
        .filter_map(|name| {
            self.lookup(name)
                .ok()
                .flatten()
                .map(|entry| (name.to_owned(), entry))
        })
        .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let file = |kind: Kind| {
            Entry::View(Arc::new(SessionFile {
                agents: Arc::clone(&self.agents),
                session: self.session.clone(),
                child: self.child.clone(),
                kind,
            }))
        };
        Ok(match name {
            "config.json" => Some(file(Kind::Config)),
            "status" => Some(file(Kind::Status)),
            "messages" => Some(file(Kind::Messages)),
            "pending" => Some(file(Kind::Pending)),
            "ctl" => Some(Entry::Control(Arc::new(Ctl {
                agents: Arc::clone(&self.agents),
                session: self.session.clone(),
            }))),
            "events" => Some(Entry::Stream(Arc::new(Events {
                agents: Arc::clone(&self.agents),
                session: self.session.clone(),
            }))),
            "progress" => Some(Entry::Stream(Arc::new(Progress {
                agents: Arc::clone(&self.agents),
                session: self.session.clone(),
            }))),
            _unknown => None,
        })
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Config,
    Status,
    Messages,
    Pending,
}

struct SessionFile {
    agents: Arc<Agents>,
    session: String,
    child: Option<Delegation>,
    kind: Kind,
}

impl View for SessionFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        let session = &self.session;
        let child = self.child.as_ref();
        self.agents.read(|dispatch| match self.kind {
            Kind::Config => {
                let document = match child {
                    Some(child) => json!({
                        "session_id": child.session_id,
                        "parent_session": child.parent_session,
                        "root_session": child.root_session,
                        "agent": child.agent,
                        "revision_id": child.revision_id,
                        "objective": child.objective,
                        "depth": child.depth,
                        "limits": child.limits,
                    }),
                    None => json!({ "session_id": session }),
                };
                Ok(format!(
                    "{}\n",
                    serde_json::to_string_pretty(&document).map_err(io::Error::other)?
                )
                .into_bytes())
            }
            Kind::Status => {
                let status = session_status(dispatch, session, child).map_err(io::Error::other)?;
                Ok(format!(
                    "{}\n",
                    serde_json::to_string_pretty(&status).map_err(io::Error::other)?
                )
                .into_bytes())
            }
            Kind::Messages | Kind::Pending => {
                let projection = Projection::new(dispatch);
                let mut lines = Vec::new();
                for (index, turn) in projection
                    .turns(session)
                    .map_err(io::Error::other)?
                    .iter()
                    .enumerate()
                {
                    let queued = matches!(
                        turn.status(),
                        QueueItemStatus::Pending | QueueItemStatus::Available
                    );
                    if matches!(self.kind, Kind::Pending) && !queued {
                        continue;
                    }
                    let input = projection.turn_input(turn).map_err(io::Error::other)?;
                    let mut line = json!({
                        "turn": index + 1,
                        "id": turn.id().as_str(),
                        "status": turn.status().to_string(),
                        "input": input,
                    });
                    if matches!(self.kind, Kind::Messages) {
                        let answer = match projection.turn_run(turn).map_err(io::Error::other)? {
                            Some(run) => {
                                let events =
                                    projection.run_events(&run).map_err(io::Error::other)?;
                                super::projection::completed_answer(&events)
                                    .ok()
                                    .flatten()
                                    .map(str::to_owned)
                            }
                            None => None,
                        };
                        line["answer"] = answer.map_or(Value::Null, Value::String);
                    }
                    lines.push(line.to_string());
                }
                let mut text = lines.join("\n");
                if !text.is_empty() {
                    text.push('\n');
                }
                Ok(text.into_bytes())
            }
        })
    }
}

/// `/agents/NAME/ctl`: queues a follow-up or cancels the child's active turns.
struct Ctl {
    agents: Arc<Agents>,
    session: String,
}

impl Control for Ctl {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        let record: Value = serde_json::from_slice(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let mut params = Map::new();
        params.insert("id".to_owned(), json!(self.session));
        match record.get("op").and_then(Value::as_str) {
            Some("send") => {
                let text = record
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "send needs text")
                    })?;
                params.insert("action".to_owned(), json!("send"));
                params.insert("text".to_owned(), json!(text));
                if let Some(key) = record.get("id").and_then(Value::as_str) {
                    params.insert("key".to_owned(), json!(key));
                }
                // Only a session's own ctl names what it runs as: a first turn
                // its agent, revision, and context, a later one a revision or
                // context of its own. A child inherits from its latest turn.
                if self.session == self.agents.session {
                    for field in ["agent", "revision_id", "context"] {
                        if let Some(value) = record.get(field) {
                            params.insert(field.to_owned(), value.clone());
                        }
                    }
                }
            }
            Some("cancel") => {
                params.insert("action".to_owned(), json!("cancel"));
                params.insert(
                    "cascade".to_owned(),
                    json!(
                        record
                            .get("cascade")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    ),
                );
            }
            _other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "op must be send or cancel",
                ));
            }
        }
        let status = self.agents.act(params)?;
        Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&status).map_err(io::Error::other)?
        )
        .into_bytes())
    }
}

/// `events`: the session's journal as it grows.
struct Events {
    agents: Arc<Agents>,
    session: String,
}

impl Stream for Events {
    fn open(&self) -> io::Result<Box<dyn Reader>> {
        Ok(Box::new(EventsReader {
            agents: Arc::clone(&self.agents),
            observations: Observations::open(&self.agents, &self.session),
            session: self.session.clone(),
            base: None,
            served: 0,
            next_cursor: 0,
            buffered: Vec::new(),
        }))
    }
}

/// One open of `events`. The first read's offset is the cursor to start
/// after, and every later offset is that first one plus the bytes served,
/// so `cat` reads from the beginning and a client that saw cursor 41 reads
/// at 41 and gets what followed. Bytes at a position never change: the
/// journal is append-only.
///
/// Observations reported while the file is open are interleaved as lines
/// without a cursor. They are drained before the journal is consulted,
/// because a run reports its observations before the actor commits the
/// event that ends it, so a reader never sees a turn end with observations
/// still to come.
struct EventsReader {
    agents: Arc<Agents>,
    observations: Observations,
    session: String,
    base: Option<u64>,
    served: u64,
    next_cursor: u64,
    buffered: Vec<u8>,
}

impl Reader for EventsReader {
    fn read(&mut self, offset: u64, count: u32) -> io::Result<Option<Vec<u8>>> {
        let base = match self.base {
            Some(base) => base,
            None => {
                self.base = Some(offset);
                self.next_cursor = offset;
                offset
            }
        };
        if offset.checked_sub(base) != Some(self.served) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "events are read in order from the first offset",
            ));
        }
        if self.buffered.is_empty() {
            self.observations.drain(&mut self.buffered)?;
        }
        if self.buffered.is_empty() {
            let session = self.session.clone();
            let after = self.next_cursor;
            let batch = self.agents.read(|dispatch| {
                super::observation::read_events(dispatch, Some(&session), after)
            })?;
            if batch.events.is_empty() {
                return Ok(None);
            }
            for event in &batch.events {
                serde_json::to_writer(&mut self.buffered, event).map_err(io::Error::other)?;
                self.buffered.push(b'\n');
            }
            self.next_cursor = batch.next;
        }
        let taken = (count as usize).min(self.buffered.len());
        let bytes: Vec<u8> = self.buffered.drain(..taken).collect();
        self.served += bytes.len() as u64;
        Ok(Some(bytes))
    }

    fn wake(&self) -> Wake {
        self.agents.streams.wake.clone()
    }
}

/// A subscription to the runtime's observations, kept to one session.
struct Observations {
    receiver: broadcast::Receiver<AgentProgress>,
    session: String,
}

impl Observations {
    fn open(agents: &Agents, session: &str) -> Self {
        Self {
            receiver: agents.streams.progress.subscribe(),
            session: session.to_owned(),
        }
    }

    /// Appends every observation that arrived since the last drain as a
    /// line, and one gap line for each stretch the reader was too slow for.
    /// Returns whether the runtime has stopped reporting for good.
    fn drain(&mut self, lines: &mut Vec<u8>) -> io::Result<bool> {
        loop {
            match self.receiver.try_recv() {
                Ok(update) => {
                    if update.session_id != self.session {
                        continue;
                    }
                    serde_json::to_writer(&mut *lines, &update).map_err(io::Error::other)?;
                    lines.push(b'\n');
                }
                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                    serde_json::to_writer(&mut *lines, &json!({"gap": true, "skipped": skipped}))
                        .map_err(io::Error::other)?;
                    lines.push(b'\n');
                }
                Err(broadcast::error::TryRecvError::Empty) => return Ok(false),
                Err(broadcast::error::TryRecvError::Closed) => return Ok(true),
            }
        }
    }
}

/// `progress`: what the session's running turns report and the journal
/// does not keep, from the moment the file is opened.
struct Progress {
    agents: Arc<Agents>,
    session: String,
}

impl Stream for Progress {
    fn open(&self) -> io::Result<Box<dyn Reader>> {
        Ok(Box::new(ProgressReader {
            observations: Observations::open(&self.agents, &self.session),
            wake: self.agents.streams.wake.clone(),
            pending: Vec::new(),
        }))
    }
}

/// One open of `progress`. The offset is ignored: what is transient has no
/// position to return to. A reader that fell behind gets one gap line and
/// continues with what is still held.
struct ProgressReader {
    observations: Observations,
    wake: Wake,
    pending: Vec<u8>,
}

impl Reader for ProgressReader {
    fn read(&mut self, _offset: u64, count: u32) -> io::Result<Option<Vec<u8>>> {
        let closed = self.observations.drain(&mut self.pending)?;
        if self.pending.is_empty() {
            return Ok(closed.then(Vec::new));
        }
        let taken = (count as usize).min(self.pending.len());
        Ok(Some(self.pending.drain(..taken).collect()))
    }

    fn wake(&self) -> Wake {
        self.wake.clone()
    }
}

/// Mounts `/agents` for `session`.
pub(crate) fn mount(
    session: &str,
    database: PathBuf,
    control: SessionControl,
    append: AppendEvent,
    streams: Streams,
) -> Entry {
    Entry::Directory(Arc::new(AgentsListing(Agents::new(
        session, database, control, append, streams,
    ))))
}
