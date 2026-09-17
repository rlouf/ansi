//! Sessions as files: `/agents` in every session's namespace.
//!
//! Whoever is attached to a session's namespace, the model in its shell or a
//! frontend on the host, finds the session itself at `/agents/self` and its
//! children beside it, one directory each, all of one shape, described in
//! [`session`]. A child is created by writing a record to `/agents/new`. The
//! tree is rooted at whoever is looking, so a frontend and the model use the
//! same paths and no session id appears in one. Writes go to the runtime
//! actor through the same session-control actions the CLI uses, so admission
//! limits, lineage, and cancellation apply unchanged; reads use a read-only
//! connection and never wait on the actor. The same directories are served
//! to a trusted client under the namespace root's `sessions/`, by id.

mod session;
mod streams;

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ansi_dispatch::Dispatch;
use ansi_journal::Event;
use ansi_ninep::{Control, Entry, Listing, View, Wake};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use super::Projection;
use super::runtime::{AgentProgress, RuntimeError};
use super::runtime_services::{Delegation, delegations};
use session::Agent;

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
objective at once and inherits this session's agent, revision, and workspace unless the \
record names agent, revision_id, and cwd of its own.\n\n\
The turn is the unit. Each directory has turns/N/ for its turns, numbered from one: \
input is the prompt, answer is the completed answer and a read of it waits until the \
answer exists, status is queued, running, completed, cancelled, or failed, progress is \
what the turn reports while it runs, item.json and attempts are the runtime's records. \
To wait for a child's answer, read turns/N/answer. status at the top is the session's \
one summary; config.json says how it was admitted, session.json is the runtime's \
record, questions what its runs asked, and agents/ its own children.\n\n\
events is the session's journal, one event per line with its cursor, and the source \
the other files are computed from. The offset of the first read is the cursor to \
start after, 0 for the beginning; read on from there and a read at the end waits \
for what comes next. While the file is open, what a running turn reports and the \
journal does not keep is interleaved in order as lines without a cursor, each an \
observation; a line {\"gap\":true} means some were missed. progress is those \
transient lines alone, from the moment the file is opened.\n\n\
ctl takes one JSON line with an op: send {\"text\"} queues a turn and the reply's \
queued field names its number, queue item, and run; cancel {\"cascade\"?} cancels \
active turns; answer {\"text\",\"question_id\"?} answers a question; claim_input, \
wait_on, wait_off, and history_notice carry what the runtime's session control takes \
for them. A session's first turn, sent to its own ctl, also names agent, revision_id, \
and context.\n";

/// The `/agents` directory of one session.
pub(crate) struct Agents {
    pub(super) session: String,
    database: PathBuf,
    control: SessionControl,
    append: AppendEvent,
    pub(super) streams: Streams,
    reader: Mutex<Option<Dispatch>>,
    /// The `/agents` of other sessions reached through this one's children,
    /// kept so their read-only connections are reused.
    siblings: Mutex<BTreeMap<String, Arc<Agents>>>,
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
            siblings: Mutex::default(),
        })
    }

    /// The `/agents` of `session`: this one when it is this session's, and
    /// otherwise a sibling made on first use.
    pub(super) fn for_session(self: &Arc<Self>, session: &str) -> Arc<Self> {
        if session == self.session {
            return Arc::clone(self);
        }
        let mut siblings = self
            .siblings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(siblings.entry(session.to_owned()).or_insert_with(|| {
            Agents::new(
                session,
                self.database.clone(),
                Arc::clone(&self.control),
                Arc::clone(&self.append),
                self.streams.clone(),
            )
        }))
    }

    /// Runs one read against this session's read-only connection.
    pub(super) fn read<T>(&self, read: impl FnOnce(&Dispatch) -> io::Result<T>) -> io::Result<T> {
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
    pub(crate) fn own(self: &Arc<Self>) -> io::Result<Entry> {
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
    pub(super) fn act(&self, mut params: Map<String, Value>) -> io::Result<Value> {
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

/// Makes the `/agents` directory of any session, and keeps each one made so
/// its read-only connection is reused: every actor's mount, and the root's
/// `sessions/` for a trusted client, come from here.
pub(crate) struct Directories {
    database: PathBuf,
    control: SessionControl,
    append: AppendEvent,
    streams: Streams,
    made: Mutex<BTreeMap<String, Arc<Agents>>>,
}

impl Directories {
    pub(crate) fn new(
        database: PathBuf,
        control: SessionControl,
        append: AppendEvent,
        streams: Streams,
    ) -> Arc<Self> {
        Arc::new(Self {
            database,
            control,
            append,
            streams,
            made: Mutex::default(),
        })
    }

    /// The [`Agents`] of `session`, made on first use.
    pub(crate) fn agents(&self, session: &str) -> Arc<Agents> {
        let mut made = self
            .made
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(made.entry(session.to_owned()).or_insert_with(|| {
            Agents::new(
                session,
                self.database.clone(),
                Arc::clone(&self.control),
                Arc::clone(&self.append),
                self.streams.clone(),
            )
        }))
    }

    /// The `/agents` entry mounted in `session`'s actor.
    pub(crate) fn mount(&self, session: &str) -> Entry {
        Entry::Directory(Arc::new(AgentsListing {
            agents: self.agents(session),
            with_self: true,
        }))
    }

    /// The directory of `session` itself, as `/agents/self` shows it.
    ///
    /// # Errors
    ///
    /// Returns an error when the journal cannot be read.
    pub(crate) fn session(&self, session: &str) -> io::Result<Entry> {
        self.agents(session).own()
    }
}

/// The `/agents` directory: a handle to [`Agents`] that its children can
/// hold. At the root of a namespace it holds `self`; inside a session's
/// directory, where the directory itself is the self, it does not.
pub(super) struct AgentsListing {
    pub(super) agents: Arc<Agents>,
    pub(super) with_self: bool,
}

impl Listing for AgentsListing {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let agents = &self.agents;
        let mut entries = vec![
            ("help".to_owned(), Entry::View(Arc::new(Help))),
            (
                "new".to_owned(),
                Entry::Control(Arc::new(New(Arc::clone(agents)))),
            ),
        ];
        if self.with_self {
            entries.push(("self".to_owned(), agents.own()?));
        }
        for (name, child) in agents.read(|dispatch| agents.children(dispatch))? {
            entries.push((name, agents.directory(child)));
        }
        Ok(entries)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let agents = &self.agents;
        match name {
            "help" => Ok(Some(Entry::View(Arc::new(Help)))),
            "new" => Ok(Some(Entry::Control(Arc::new(New(Arc::clone(agents)))))),
            "self" if self.with_self => Ok(Some(agents.own()?)),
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
        params.insert("parent".to_owned(), json!(self.0.session));
        // A child inherits the revision, agent, and working directory of
        // its parent's latest turn unless the record names them: a shell
        // session with no turn of its own names them from the CLI.
        let named = |field: &str| record.get(field).and_then(Value::as_str);
        match (named("revision_id"), named("agent"), named("cwd")) {
            (Some(revision), Some(agent), Some(cwd)) => {
                params.insert("revision_id".to_owned(), json!(revision));
                params.insert("agent".to_owned(), json!(agent));
                params.insert("cwd".to_owned(), json!(cwd));
            }
            _inherited => {
                let (revision, agent, cwd) = self
                    .0
                    .read(|dispatch| parent_context(dispatch, &self.0.session))?;
                params.insert("revision_id".to_owned(), json!(revision));
                params.insert("agent".to_owned(), json!(agent));
                params.insert("cwd".to_owned(), json!(cwd));
            }
        }
        for field in ["stdin", "history_notice", "strict_filter", "lease"] {
            if let Some(value) = record.get(field).filter(|value| !value.is_null()) {
                params.insert(field.to_owned(), value.clone());
            }
        }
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
            (self.0.append)(crate::host::interactive::session_name_event(
                &id,
                Some(name),
                now,
            ))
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
