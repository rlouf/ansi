//! Typed sessions over a provisioned runtime. The runtime owns the workspace,
//! model selection, agent revision, credentials, and durable state.
use std::io;
use std::net::ToSocketAddrs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub mod local;
pub use ansi_client::Endpoint;
use ansi_client::{Namespace, follow_endpoint};
use ansi_interpreter::{InterpreterEvent, TurnInspection, TurnOutcome};
use ansi_protocol::{AgentProgress, Event, Selection, SessionIndexEntry, select_session};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;

fn invalid(message: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}
fn decode<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(invalid)
}
fn records<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<Vec<T>> {
    let mut result = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        if !line.is_empty() {
            result.push(decode(line)?);
        }
    }
    Ok(result)
}

/// Parses an explicit Unix socket or TCP address. TCP requires a trusted network.
pub fn endpoint(address: &str) -> io::Result<Endpoint> {
    if let Some(path) = address.strip_prefix("unix://") {
        if !Path::new(path).is_absolute() {
            return Err(invalid("expected unix:///absolute/socket"));
        }
        return Ok(Endpoint::Unix(path.into()));
    }
    let addr = address.strip_prefix("tcp://").unwrap_or(address);
    let mut result = addr.to_socket_addrs()?;
    result
        .next()
        .map(Endpoint::Tcp)
        .ok_or_else(|| invalid("no address for runtime"))
}

/// A version-checked connection to the trusted root.
pub struct Runtime {
    endpoint: Endpoint,
    root: Namespace,
}
impl Runtime {
    /// Checks the namespace contract before making any requests.
    pub fn connect(endpoint: Endpoint) -> io::Result<Self> {
        let root = Namespace::connect(&endpoint, "")?;
        if root.read("version")?.trim_ascii() != ansi_protocol::NAMESPACE_VERSION.as_bytes() {
            return Err(invalid("unsupported ansi namespace version"));
        }
        Ok(Self { endpoint, root })
    }
    /// Reads the runtime and active project summary.
    pub fn status(&self) -> io::Result<Value> {
        decode(&self.root.read("status")?)
    }
    /// Reads retained sessions in one request.
    pub fn sessions(&self) -> io::Result<Vec<SessionIndexEntry>> {
        records(&self.root.read("sessions/index")?)
    }
    /// Resolves an unambiguous name, ID, or ID prefix on the server.
    pub fn resume(&self, selector: &str) -> io::Result<Session> {
        let sessions = self.sessions()?;
        match select_session(
            sessions.iter().map(|s| (s.id.as_str(), s.name.as_deref())),
            selector,
        ) {
            Selection::Unique(id) => Ok(Session {
                id,
                agent: None,
                local: None,
                disconnected: Arc::default(),
            }),
            Selection::None => Err(io::Error::new(io::ErrorKind::NotFound, "session not found")),
            Selection::Ambiguous => Err(invalid("ambiguous session selector")),
        }
    }
    /// Creates a handle. The first send atomically admits the session.
    pub fn spawn(&self, agent: &str) -> io::Result<Session> {
        let status = self.status()?;
        let agents = status["project"]["agents"]
            .as_array()
            .ok_or_else(|| invalid("missing active project agents"))?;
        if !agents.iter().any(|a| a["slug"] == agent) {
            return Err(invalid(format!("no active agent named {agent}")));
        }
        Ok(Session {
            id: Uuid::new_v4().to_string(),
            agent: Some(agent.to_owned()),
            local: None,
            disconnected: Arc::default(),
        })
    }
    fn actor(&self, session: &Session) -> io::Result<Namespace> {
        if session.id.is_empty() {
            return Err(invalid("missing session id"));
        }
        Namespace::connect(&self.endpoint, &session.id)
    }
    /// Sends a prompt with an explicit retry key. Reuse the key on ambiguous transport failure.
    pub fn send(
        &self,
        session: &mut Session,
        text: &str,
        input: Option<&Value>,
        key: &str,
    ) -> io::Result<Receipt> {
        if key.trim().is_empty() {
            return Err(invalid("missing submission key"));
        }
        let mut record = json!({"op":"send","text":text,"key":key});
        if let Some(agent) = &session.agent {
            record["agent"] = json!(agent);
        }
        if let Some(binding) = &session.local {
            record["revision_id"] = json!(binding.revision);
            record["context"] =
                json!({"mode":"standalone","cwd":binding.cwd,"frontend_id":binding.frontend});
        }
        if let Some(input) = input {
            if !input.is_object() {
                return Err(invalid("input must be a JSON object"));
            }
            record["input"] = input.clone();
        }
        #[derive(Deserialize)]
        struct Reply {
            queued: Receipt,
        }
        let reply: Reply = decode(&self.actor(session)?.call("sessions/self/ctl", &record)?)?;
        if reply.queued.run_id.is_empty()
            || reply.queued.queue_item_id.is_empty()
            || reply.queued.turn == 0
        {
            return Err(invalid("invalid queued turn"));
        }
        session.agent = None;
        Ok(reply.queued)
    }
    /// Returns the next one-based turn without walking the retained transcript.
    pub fn next_turn(&self, session: &Session) -> io::Result<u64> {
        if session.agent.is_some() {
            return Ok(1);
        }
        let names = self.actor(session)?.list("sessions/self/turns")?;
        Ok(names.len() as u64 + 1)
    }

    /// Forks at the selected retained turn using the session control file.
    pub fn fork(&self, session: &Session, turn: u64) -> io::Result<Session> {
        let reply: Value = decode(
            &self
                .actor(session)?
                .call("sessions/self/ctl", &json!({"op":"fork","turn":turn}))?,
        )?;
        self.resume(
            reply["session"]
                .as_str()
                .ok_or_else(|| invalid("missing fork identity"))?,
        )
    }
    /// Cancels only the named run. Never escalates to session-wide cancellation.
    pub fn cancel(&self, session: &Session, run: &str) -> io::Result<()> {
        if run.trim().is_empty() {
            return Err(invalid("missing run id"));
        }
        self.actor(session)?.call(
            "sessions/self/ctl",
            &json!({"op":"cancel","run":run,"cascade":false}),
        )?;
        Ok(())
    }
    /// Replays retained outputs in numeric turn order, using the same projection as the host.
    pub fn history(&self, session: &Session) -> io::Result<Vec<TurnInspection>> {
        if session.agent.is_some() {
            return Ok(Vec::new());
        }
        let actor = self.actor(session)?;
        let mut turns = Vec::new();
        for name in actor.list("sessions/self/turns")? {
            if let Ok(n) = name.parse::<u64>()
                && n > 0
            {
                turns.push(n);
            }
        }
        turns.sort_unstable();
        let mut history = Vec::new();
        for n in turns {
            history.push(self.inspect(&actor, n)?.0);
        }
        Ok(history)
    }
    fn inspect(&self, actor: &Namespace, turn: u64) -> io::Result<(TurnInspection, Vec<Event>)> {
        #[derive(Deserialize)]
        struct Item {
            event_id: String,
        }
        #[derive(Deserialize)]
        struct Attempt {
            run_id: Option<String>,
        }
        let path = format!("sessions/self/turns/{turn}");
        let item: Item = decode(&actor.read(&format!("{path}/item.json"))?)?;
        let request: Event = decode(
            &self
                .root
                .read(&format!("journal/events/{}", item.event_id))?,
        )?;
        let attempts: Vec<Attempt> = records(&actor.read(&format!("{path}/attempts"))?)?;
        let events = match attempts.last().and_then(|a| a.run_id.as_deref()) {
            Some(run) => records(&self.root.call("journal/query", &json!({"run_id":run}))?)?,
            None => Vec::new(),
        };
        let input = request
            .payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let shell = matches!(
            request
                .payload
                .get("context")
                .and_then(|c| c["mode"].as_str()),
            Some("shell" | "delegated" | "job")
        );
        let output = ansi_protocol::turn_output(&events, shell);
        Ok((
            TurnInspection {
                turn,
                input,
                output,
            },
            events,
        ))
    }
    /// Subscribes before submitting so very short turns cannot outrun the observer.
    pub fn prompt(
        &self,
        session: &mut Session,
        text: &str,
        input: Option<&Value>,
        key: &str,
        cancel: &AtomicBool,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> io::Result<TurnOutcome> {
        let follower = follow_endpoint(
            &self.endpoint,
            &session.id,
            "sessions/self/progress",
            0,
            |line| serde_json::from_slice::<AgentProgress>(line).ok(),
        )?;
        let started = Instant::now();
        let receipt = self.send(session, text, input, key)?;
        let actor = self.actor(session)?;
        let turn = receipt.turn;
        let path = format!("sessions/self/turns/{turn}/status");
        emit(InterpreterEvent::TurnStarted {
            turn,
            input: text.to_owned(),
        });
        let mut cancelled = false;
        let mut check = Instant::now();
        let mut streamed = false;
        let outcome = loop {
            if session.disconnected.load(Ordering::SeqCst) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if !cancelled && cancel.load(Ordering::SeqCst) {
                self.cancel(session, &receipt.run_id)?;
                cancelled = true;
            }
            if Instant::now() >= check {
                match actor.read(&path)?.trim_ascii() {
                    b"queued" | b"running" => {}
                    b"completed" => break TurnOutcome::Succeeded,
                    b"cancelled" => break TurnOutcome::Cancelled,
                    b"failed" | b"dead_lettered" | b"unhandled" => break TurnOutcome::Failed,
                    _ => return Err(invalid("invalid turn status")),
                }
                check = Instant::now() + Duration::from_millis(100);
            }
            match follower.items.recv_timeout(Duration::from_millis(50)) {
                Ok(update) if update.queue_item_id == receipt.queue_item_id => {
                    for event in ansi_protocol::progress_events(update.observation) {
                        if !matches!(
                            event,
                            InterpreterEvent::ReasoningDelta(_) | InterpreterEvent::Status(_)
                        ) {
                            streamed = true;
                        }
                        emit(event);
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("runtime disconnected during turn"));
                }
                _ => {}
            }
        };
        let (inspection, events) = self.inspect(&actor, turn)?;
        if !streamed {
            for output in inspection.output {
                emit(output.into());
            }
        }
        let outcome = match ansi_protocol::completed_answer(&events) {
            Err(message) => {
                emit(InterpreterEvent::Error(message.into()));
                TurnOutcome::Failed
            }
            Ok(Some(answer)) if streamed => {
                emit(InterpreterEvent::AssistantText(answer.to_owned()));
                outcome
            }
            _ => outcome,
        };
        let steps = events
            .iter()
            .filter(|e| e.event_type == ansi_protocol::MODEL_CALL_EVENT)
            .count();
        emit(InterpreterEvent::TurnFinished {
            turn,
            outcome,
            steps,
            elapsed_millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        Ok(outcome)
    }
}

/// A newly allocated or retained session identity.
pub struct Session {
    id: String,
    agent: Option<String>,
    local: Option<local::Binding>,
    disconnected: Arc<AtomicBool>,
}
impl Session {
    /// Stops observing a turn when its output closes. The runtime keeps the run.
    pub fn disconnection_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.disconnected)
    }

    /// Returns the public session identifier.
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Stable identifiers returned by admission and keyed retry.
#[derive(Debug, Serialize, Deserialize)]
pub struct Receipt {
    /// One-based turn number.
    pub turn: u64,
    /// Reserved run for targeted cancellation.
    pub run_id: String,
    /// Durable queue item.
    pub queue_item_id: String,
    /// Original submission event.
    pub event_id: String,
}
