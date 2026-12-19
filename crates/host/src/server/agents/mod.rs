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
use ansi_ninep::{
    ACTION_SPEC_VERSION, Action, ActionError, ActionErrorCode, ActionId, ActionOutcome, ActionSpec,
    CompiledSchema, Control, Entry, Listing, Wake,
};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use crate::Projection;
use crate::journal_read::SharedReaders;
use crate::namespace::actions::stub_entry;
use crate::runtime::{AgentProgress, RuntimeError};
use crate::runtime_services::{Delegation, delegations};
use crate::session_request::{Admission, SessionRequest};
use session::Agent;

/// What the growing files are served from: the runtime's transient
/// observations, and the signal fired when a commit or an observation
/// arrives.
#[derive(Clone)]
pub(crate) struct Streams {
    pub(crate) wake: Wake,
    pub(crate) progress: broadcast::Sender<AgentProgress>,
    /// Says why a turn of the second session could never start while the
    /// first keeps running, when that is so.
    pub(crate) dead_end: DeadEnd,
}

/// Asks the runtime whether a read by one session of another's answer could
/// ever be served: `(reader, target)` to the reason it could not.
pub(crate) type DeadEnd = Arc<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;

/// Sends one session-control request to the runtime actor.
pub(crate) type SessionControl =
    Arc<dyn Fn(crate::SessionEnvelope) -> Result<Value, RuntimeError> + Send + Sync>;
const HELP: &str = "/sessions holds this session at self and its children beside it, one \
directory per child, named by the child's name or session id.\n\n\
Executable commands (run any with --help or --describe):\n\
  /sessions/spawn --objective \"...\" [--name NAME] [--agent SLUG] [--cwd PATH] [--key KEY]\n\
      Create a child session (returns {\"id\":\"...\",\"path\":\"/sessions/<name-or-id>\"}).\n\
      The child is told this session's recent turns and commands. Add \
--parent-context explicit to send only the objective, --stdin and --input; a session \
admitted that way sends its own children no more.\n\
  /sessions/send --session <name-or-id> --text \"...\" [--key KEY]\n\
      Send a follow-up turn to a child session (or self).\n\
  /sessions/cancel --session <name-or-id> [--cascade]\n\
      Cancel active turns on a session.\n\n\
The turn is the unit. Each directory has turns/N/ for its turns, numbered from one: \
input is the prompt, answer is the completed answer and a read of it waits until the \
answer exists, status is queued, running, completed, cancelled, or failed, progress is \
what the turn reports while it runs, item.json and attempts are the runtime's records. \
To wait for a child's answer, read turns/N/answer. result is the answer the session came \
to rest on: a read of it waits while the session is running, queued or parked on a wait, \
so it follows a child through every turn it takes. status at the top is the session's \
one summary, and reads waiting, with waiting_on, while the session is parked on a wait; config.json says how it was admitted, session.json is the runtime's \
record, and sessions/ its own children.\n\n\
Two ways to wait for children:\n\
  Stay in the turn. Read turns/N/answer, or result for a child that takes several turns. \
This turn is held until the child answers, which suits a child that answers in seconds.\n\
  Park. After spawning, run /events/wait --all '[{\"children\": \"all\"}]' (or name one \
with {\"child\": \"<name>\"}, and add --deadline). The turn ends, nothing is held while \
the children work, and the next turn receives each child's result. Prefer this for \
anything longer, and whenever you wait on several things: the same wait can also name an \
event or your mailbox ({\"mail\": true}, see /mailbox/help).\n\
A child may park too; you are told it is done when it comes to rest, not when its first \
turn ends.\n\
A read of answer or result that fails with \"Resource deadlock avoided\" means the child \
cannot start while this turn runs: no delegated slot is free for it, or this turn holds a \
lock it needs. Do not retry the read; park, and the child runs.\n\n\
Raw 9P controls (/sessions/new and /sessions/<id>/ctl) remain available for frontends \
and direct 9P clients.\n";

/// The `/agents` directory of one session.
pub(crate) struct Agents {
    pub(super) session: String,
    /// The root actor session that mounted this namespace tree. Differs from
    /// `session` when descended into a child's nested `/sessions/<child>/sessions/`.
    pub(super) root_session: String,
    readers: Arc<SharedReaders>,
    control: SessionControl,
    pub(super) streams: Streams,
    /// The `/sessions` of other sessions reached through this one's children.
    siblings: Mutex<BTreeMap<String, Arc<Agents>>>,
}

impl Agents {
    pub(crate) fn new(
        session: &str,
        readers: Arc<SharedReaders>,
        control: SessionControl,
        streams: Streams,
    ) -> Arc<Self> {
        Self::with_root(session, session, readers, control, streams)
    }

    fn with_root(
        session: &str,
        root_session: &str,
        readers: Arc<SharedReaders>,
        control: SessionControl,
        streams: Streams,
    ) -> Arc<Self> {
        Arc::new(Self {
            session: session.to_owned(),
            root_session: root_session.to_owned(),
            readers,
            control,
            streams,
            siblings: Mutex::default(),
        })
    }

    /// The `/agents` of `session`: this one when it is this session's, and
    /// otherwise a sibling made on first use while preserving the mounted
    /// actor's `root_session` identity.
    pub(super) fn for_session(self: &Arc<Self>, session: &str) -> Arc<Self> {
        if session == self.session {
            return Arc::clone(self);
        }
        let mut siblings = self
            .siblings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(siblings.entry(session.to_owned()).or_insert_with(|| {
            Agents::with_root(
                session,
                &self.root_session,
                Arc::clone(&self.readers),
                Arc::clone(&self.control),
                self.streams.clone(),
            )
        }))
    }

    /// Runs one read on a shared read-only connection.
    pub(super) fn read<T>(&self, read: impl FnOnce(&Dispatch) -> io::Result<T>) -> io::Result<T> {
        self.readers.read(read)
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
    /// the namespace is the session's own, so its origin is trusted when
    /// `trusted` is true (named runtime socket) or marked `"guest"` when
    /// arriving from the untrusted VM/lease private socket.
    pub(super) fn act(&self, params: Map<String, Value>) -> io::Result<Value> {
        self.act_with_trust(params, true)
    }

    pub(super) fn act_with_trust(
        &self,
        mut params: Map<String, Value>,
        trusted: bool,
    ) -> io::Result<Value> {
        let origin = if trusted { "namespace" } else { "guest" };
        params.insert("origin".to_owned(), json!(origin));
        if !trusted {
            params.insert("caller_session".to_owned(), json!(self.root_session));
        }
        let envelope = crate::SessionEnvelope::parse(params)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        (self.control)(envelope).map_err(io::Error::other)
    }

    /// One adapter boundary for addressed session operations. Target selection
    /// and wire spelling are adapter concerns; the actor owns their effects.
    fn control_session(
        &self,
        target: &str,
        op: &str,
        record: Map<String, Value>,
        fallback_key: Option<&str>,
        trusted: bool,
    ) -> io::Result<Value> {
        let own = target == self.session;
        if !trusted {
            if self.session != self.root_session {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "an agent can control only itself or its direct children",
                ));
            }
            if matches!(op, "name" | "fork" | "bind" | "command") {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "a fact about a session is stated by its frontend, not by an agent",
                ));
            }
            if op == "send" && own {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "an agent can send follow-ups only to its direct children",
                ));
            }
        }
        let mut params = Map::new();
        params.insert("action".to_owned(), json!(op));
        params.insert("id".to_owned(), json!(target));
        for (field, value) in record {
            match field.as_str() {
                "op" | "session" | "id" | "action" | "origin" | "caller_session" => {}
                "agent" | "revision_id" | "context" if !trusted || !own || op != "send" => {}
                _passed => {
                    params.insert(field, value);
                }
            }
        }
        if op == "send" {
            if !params.contains_key("key")
                && let Some(key) = fallback_key
            {
                params.insert("key".to_owned(), json!(key));
            }
            if params
                .get("text")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "send needs text",
                ));
            }
        }
        self.act_with_trust(params, trusted)
    }

    fn directory(self: &Arc<Self>, child: Delegation) -> Entry {
        Entry::Directory(Arc::new(Agent {
            agents: Arc::clone(self),
            session: child.session_id.clone(),
            child: Some(child),
        }))
    }
}

/// Makes the `/agents` directory of any session, and keeps each one made:
/// every actor's mount, and the root's `sessions/` for a trusted client,
/// come from here, and all of them read through one shared set of
/// connections.
pub(crate) struct Directories {
    readers: Arc<SharedReaders>,
    control: SessionControl,
    streams: Streams,
    made: Mutex<BTreeMap<String, Arc<Agents>>>,
}

impl Directories {
    pub(crate) fn new(
        readers: Arc<SharedReaders>,
        control: SessionControl,
        streams: Streams,
    ) -> Arc<Self> {
        Arc::new(Self {
            readers,
            control,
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
                Arc::clone(&self.readers),
                Arc::clone(&self.control),
                self.streams.clone(),
            )
        }))
    }

    /// The `/sessions` entry mounted in `session`'s actor.
    pub(crate) fn mount(&self, session: &str) -> Entry {
        Entry::Directory(Arc::new(AgentsListing {
            agents: self.agents(session),
            with_self: true,
        }))
    }

    /// Returns the synchronous [`Action`]s backing `/sessions/{spawn,send,cancel,answer}`.
    pub(crate) fn actions(&self, session: &str) -> Vec<(ActionId, Arc<dyn Action>)> {
        let agents = self.agents(session);
        [
            SessionAction::new(
                "spawn",
                "Create and start a child session.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["objective"],
                    "properties": {
                        "objective": { "type": "string", "minLength": 1, "description": "Initial prompt/objective for the child session" },
                        "name": { "type": "string", "minLength": 1, "description": "Optional human-readable child name" },
                        "agent": { "type": "string", "minLength": 1, "description": "Optional declared agent slug (defaults to parent's agent)" },
                        "cwd": { "type": "string", "minLength": 1, "description": "Optional working directory (defaults to parent's cwd)" },
                        "revision_id": { "type": "string", "minLength": 1, "description": "Optional project revision id" },
                        "key": { "type": "string", "minLength": 1, "description": "Optional idempotency key" },
                        "stdin": { "type": "string", "description": "Optional stdin evidence text" },
                        "input": { "type": "object", "description": "Structured input for the first turn" },
                        "parent_context": { "type": "string", "enum": ["brief", "explicit"], "description": "What the child is told of this session: 'brief' sends its recent turns and commands, 'explicit' sends only the objective, stdin and input. Defaults to this session's own mode, which is 'brief' unless it was admitted with 'explicit'; a session admitted with 'explicit' cannot ask for 'brief'" }
                    }
                }),
                Arc::clone(&agents),
            ),
            SessionAction::new(
                "send",
                "Queue a follow-up turn on a child session or self.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["session", "text"],
                    "properties": {
                        "session": { "type": "string", "minLength": 1, "description": "Child name, session id, /sessions/<name>, or 'self'" },
                        "text": { "type": "string", "minLength": 1, "description": "Prompt text to send" },
                        "input": { "type": "object", "description": "Structured input for this turn" },
                        "key": { "type": "string", "minLength": 1, "description": "Optional idempotency key" }
                    }
                }),
                Arc::clone(&agents),
            ),
            SessionAction::new(
                "cancel",
                "Cancel active turns on a session.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["session"],
                    "properties": {
                        "session": { "type": "string", "minLength": 1, "description": "Child name, session id, /sessions/<name>, or 'self'" },
                        "cascade": { "type": "boolean", "description": "Also cancel child sessions recursively" }
                    }
                }),
                agents,
            ),
        ]
        .into_iter()
        .map(|action| (action.spec.id.clone(), Arc::new(action) as Arc<dyn Action>))
        .collect()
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
            ("help".to_owned(), Entry::File(Arc::from(HELP.as_bytes()))),
            (
                "new".to_owned(),
                Entry::Control(Arc::new(New(Arc::clone(agents)))),
            ),
        ];
        if self.with_self {
            for op in ["spawn", "send", "cancel"] {
                entries.push((
                    op.to_owned(),
                    stub_entry(&ActionId::new("sessions", op).expect("valid id")),
                ));
            }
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
            "help" => Ok(Some(Entry::File(Arc::from(HELP.as_bytes())))),
            "new" => Ok(Some(Entry::Control(Arc::new(New(Arc::clone(agents)))))),
            op @ ("spawn" | "send" | "cancel") if self.with_self => Ok(Some(stub_entry(
                &ActionId::new("sessions", op).expect("valid id"),
            ))),
            "self" if self.with_self => Ok(Some(agents.own()?)),
            other => Ok(agents.child(other)?.map(|child| agents.directory(child))),
        }
    }
}

/// `/agents/new`: admits a child of this session.
struct New(Arc<Agents>);

impl New {
    fn admit(
        &self,
        record: &Value,
        fallback_key: Option<&str>,
        trusted: bool,
    ) -> io::Result<(String, String)> {
        if !trusted && self.0.session != self.0.root_session {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "an agent can spawn children only under its own /sessions",
            ));
        }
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
            .or(fallback_key)
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        // A child inherits the revision, agent, and working directory of
        // its parent's latest turn unless a trusted caller names them: a shell
        // session with no turn of its own names them from the CLI. Untrusted
        // guest calls always inherit their parent's pinned agent, revision,
        // and working directory so a sandboxed model cannot escalate.
        let named = |field: &str| record.get(field).and_then(Value::as_str);
        let (revision_id, agent, cwd) = if !trusted {
            let (parent_revision, parent_agent, parent_cwd) = self
                .0
                .read(|dispatch| parent_pins(dispatch, &self.0.session))?;
            if named("revision_id").is_some_and(|value| value != parent_revision)
                || named("agent").is_some_and(|value| value != parent_agent)
                || named("cwd").is_some_and(|value| Some(value) != parent_cwd.as_deref())
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "delegated children inherit their parent's pinned agent, revision, and working directory",
                ));
            }
            (parent_revision, parent_agent, parent_cwd)
        } else {
            match (named("revision_id"), named("agent"), named("cwd")) {
                (Some(revision), Some(agent), Some(cwd)) => {
                    (revision.to_owned(), agent.to_owned(), Some(cwd.to_owned()))
                }
                (explicit_revision, explicit_agent, explicit_cwd) => {
                    let (parent_revision, parent_agent, parent_cwd) = self
                        .0
                        .read(|dispatch| parent_pins(dispatch, &self.0.session))?;
                    (
                        explicit_revision
                            .map(str::to_owned)
                            .unwrap_or(parent_revision),
                        explicit_agent.map(str::to_owned).unwrap_or(parent_agent),
                        explicit_cwd.map(str::to_owned).or(parent_cwd),
                    )
                }
            }
        };
        let existed = if !trusted && name.is_some() {
            self.0.read(|dispatch| {
                Ok(delegations(dispatch)
                    .map_err(io::Error::other)?
                    .iter()
                    .any(|child| child.parent_session == self.0.session && child.key == key))
            })?
        } else {
            false
        };
        let admission = SessionRequest::Admit(Admission {
            parent: self.0.session.clone(),
            objective: objective.to_owned(),
            key,
            revision_id,
            agent,
            cwd: cwd.map(PathBuf::from),
            stdin: named("stdin").map(str::to_owned),
            input: match record.get("input") {
                None | Some(Value::Null) => None,
                Some(Value::Object(input)) => Some(input.clone()),
                Some(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "input must be an object",
                    ));
                }
            },
            // The runtime settles the mode against the journal: an agent can
            // narrow what its child is told and cannot widen it.
            parent_context: match record.get("parent_context") {
                None | Some(Value::Null) => None,
                Some(mode) => Some(serde_json::from_value(mode.clone()).map_err(|_error| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "parent_context must be \"brief\" or \"explicit\"",
                    )
                })?),
            },
        });
        let admitted = self.0.act_with_trust(admission.to_params(), trusted)?;
        let id = admitted
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| io::Error::other("admission returned no session id"))?
            .to_owned();
        if let Some(name) = &name
            && (trusted || !existed)
        {
            self.0.act(
                SessionRequest::Name {
                    id: id.clone(),
                    name: Some(name.clone()),
                }
                .to_params(),
            )?;
        }
        let path = format!("/sessions/{}", name.unwrap_or_else(|| id.clone()));
        Ok((id, path))
    }
}

impl Control for New {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        self.write_with_trust(line, true)
    }

    fn write_with_trust(&self, line: &[u8], trusted: bool) -> io::Result<Vec<u8>> {
        let record: Value = serde_json::from_slice(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let (_id, path) = self.admit(&record, None, trusted)?;
        Ok(format!("{path}\n").into_bytes())
    }
}

struct SessionAction {
    op: &'static str,
    spec: ActionSpec,
    validator: CompiledSchema,
    agents: Arc<Agents>,
}

impl SessionAction {
    fn new(
        op: &'static str,
        description: &'static str,
        input_schema: Value,
        agents: Arc<Agents>,
    ) -> Self {
        let id = ActionId::new("sessions", op).expect("valid static session action id");
        let validator = CompiledSchema::new(&input_schema);
        Self {
            op,
            spec: ActionSpec {
                schema_version: ACTION_SPEC_VERSION,
                id,
                description: description.to_owned(),
                input_schema,
                command_path: Some(format!("/sessions/{op}")),
                permission: None,
                synchronous: true,
            },
            validator,
            agents,
        }
    }

    fn resolve_target(&self, raw: &str) -> Result<String, ActionError> {
        let name = raw
            .trim()
            .trim_start_matches("/sessions/")
            .trim_end_matches('/');
        if name == "self" || name == self.agents.session {
            return Ok(self.agents.session.clone());
        }
        match self.agents.child(name) {
            Ok(Some(child)) => Ok(child.session_id),
            Ok(None) => Err(ActionError::new(
                ActionErrorCode::NotFound,
                format!("unknown session {raw:?}"),
            )),
            Err(error) => Err(ActionError::new(
                ActionErrorCode::Refused,
                error.to_string(),
            )),
        }
    }
}

impl Action for SessionAction {
    fn spec(&self) -> ActionSpec {
        self.spec.clone()
    }

    fn invoke(&self, key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        self.invoke_with_trust(key, input, true)
    }

    fn invoke_with_trust(
        &self,
        key: Option<&str>,
        input: Value,
        trusted: bool,
    ) -> io::Result<ActionOutcome> {
        if let Err(error) = self.validator.validate(&input) {
            return Ok(ActionOutcome::Refused(error));
        }
        if self.op == "spawn" {
            let new = New(Arc::clone(&self.agents));
            return match new.admit(&input, key, trusted) {
                Ok((id, path)) => Ok(ActionOutcome::Sync(json!({"id": id, "path": path}))),
                Err(error) => Ok(ActionOutcome::Refused(ActionError::new(
                    ActionErrorCode::Refused,
                    error.to_string(),
                ))),
            };
        }
        let target_raw = input
            .get("session")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let target_id = match self.resolve_target(target_raw) {
            Ok(id) => id,
            Err(error) => return Ok(ActionOutcome::Refused(error)),
        };
        let record = input.as_object().cloned().unwrap_or_default();
        match self
            .agents
            .control_session(&target_id, self.op, record, key, trusted)
        {
            Ok(reply) => Ok(ActionOutcome::Sync(reply)),
            Err(error) => Ok(ActionOutcome::Refused(ActionError::new(
                ActionErrorCode::Refused,
                error.to_string(),
            ))),
        }
    }
}

/// The revision, agent, and working directory a child inherits: those of
/// the session's latest turn. Event-driven daemon sessions may have no
/// `payload.context.cwd`, in which case the runtime falls back to the agent's
/// base directory in the pinned revision.
fn parent_pins(dispatch: &Dispatch, session: &str) -> io::Result<(String, String, Option<String>)> {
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
        .map(str::to_owned);
    Ok((revision, agent, cwd))
}
