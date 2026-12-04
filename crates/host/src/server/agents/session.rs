//! One session's directory, the shape shared by `/agents/self`, every
//! child under `/agents`, and every `sessions/ID` at the root.
//!
//! The turn is the unit. Each `turns/N/` holds the turn's `input`, its
//! `status`, its `answer`, which a reader waits at until it exists, and its
//! `progress` while it runs; the session's `status` is the one summary. No
//! file says what another says: `events` is the source, and every other
//! file is computed from the journal when it is opened. `ctl` carries the
//! runtime's session-control vocabulary one line at a time, and the runtime
//! judges each request as it would from any client.

use std::io;
use std::sync::Arc;

use ansi_dispatch::{QueueItem, QueueItemStatus};
use ansi_ninep::{Control, Entry, Listing, View};
use serde_json::{Map, Value, json};

use super::streams::{Answer, Events, Progress, turn_item};
use super::{Agents, AgentsListing};
use crate::Projection;
use crate::documents::{document, lines};
use crate::journal_read::JournalRead;
use crate::runtime_services::{
    Delegation, child_questions, delegations, incomplete_delegations, session_status,
};

/// The operations a session's `ctl` accepts, each the session-control
/// action of the same name.
const OPS: [&str; 11] = [
    "send",
    "cancel",
    "answer",
    "claim_input",
    "wait_on",
    "wait_off",
    "history_notice",
    "name",
    "fork",
    "bind",
    "command",
];

/// One session's directory: the session itself at `self`, or a child.
pub(super) struct Agent {
    pub(super) agents: Arc<Agents>,
    pub(super) session: String,
    /// How the session was admitted, when it is a child.
    pub(super) child: Option<Delegation>,
}

impl Listing for Agent {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok([
            "config.json",
            "session.json",
            "status",
            "ctl",
            "questions",
            "turns",
            "events",
            "progress",
            "sessions",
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
            "session.json" => Some(file(Kind::Session)),
            "status" => Some(file(Kind::Status)),
            "questions" => Some(file(Kind::Questions)),
            "turns" => Some(Entry::Directory(Arc::new(Turns {
                agents: Arc::clone(&self.agents),
                session: self.session.clone(),
            }))),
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
                turn: None,
            }))),
            // The session's own children, this same listing one level down.
            "sessions" => Some(Entry::Directory(Arc::new(AgentsListing {
                agents: self.agents.for_session(&self.session),
                with_self: false,
            }))),
            _unknown => None,
        })
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Config,
    Session,
    Status,
    Questions,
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
            Kind::Config => document(&match child {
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
            }),
            Kind::Session => {
                let id = session
                    .parse::<ansi_dispatch::SessionId>()
                    .map_err(|error| io::Error::new(io::ErrorKind::NotFound, error.to_string()))?;
                let record = dispatch
                    .session_status(&id)
                    .map_err(|error| io::Error::new(io::ErrorKind::NotFound, error.to_string()))?;
                document(&serde_json::to_value(record).map_err(io::Error::other)?)
            }
            Kind::Status => match session_status(dispatch, session, child) {
                Ok(status) => document(&status),
                // A child whose setup failed or has not finished has no
                // turn yet; its record is what the runtime knows of it.
                Err(error) => {
                    let children = delegations(dispatch).map_err(io::Error::other)?;
                    let setup = incomplete_delegations(dispatch, &children)
                        .map_err(io::Error::other)?
                        .into_iter()
                        .find(|setup| setup["id"] == *session);
                    match setup {
                        Some(setup) => document(&setup),
                        None => Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("unknown session ID {session:?}: {error}"),
                        )),
                    }
                }
            },
            Kind::Questions => document(&Value::Array(
                child_questions(dispatch, session).map_err(io::Error::other)?,
            )),
        })
    }
}

/// `turns/`: one directory per turn, numbered from one in queue order.
struct Turns {
    agents: Arc<Agents>,
    session: String,
}

impl Turns {
    fn turns(&self) -> io::Result<Vec<QueueItem>> {
        let session = self.session.clone();
        self.agents.read(|dispatch| {
            Projection::new(dispatch)
                .turns(&session)
                .map_err(io::Error::other)
        })
    }

    fn turn(&self, number: usize) -> Entry {
        Entry::Directory(Arc::new(Turn {
            agents: Arc::clone(&self.agents),
            session: self.session.clone(),
            number,
        }))
    }
}

impl Listing for Turns {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok((1..=self.turns()?.len())
            .map(|number| (number.to_string(), self.turn(number)))
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let Ok(number) = name.parse::<usize>() else {
            return Ok(None);
        };
        if number == 0 || number > self.turns()?.len() {
            return Ok(None);
        }
        Ok(Some(self.turn(number)))
    }
}

/// `turns/N/`: one turn. `input` is the prompt, `status` its state,
/// `answer` its completed answer, which a read waits for, `progress` what it
/// reports while it runs, `item.json` the queue item, `attempts` its tries.
struct Turn {
    agents: Arc<Agents>,
    session: String,
    number: usize,
}

const TURN_FILES: [&str; 6] = [
    "input",
    "status",
    "answer",
    "progress",
    "item.json",
    "attempts",
];

impl Turn {
    fn file(&self, kind: TurnKind) -> Entry {
        Entry::View(Arc::new(TurnFile {
            agents: Arc::clone(&self.agents),
            session: self.session.clone(),
            number: self.number,
            kind,
        }))
    }
}

impl Listing for Turn {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(TURN_FILES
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
        Ok(match name {
            "input" => Some(self.file(TurnKind::Input)),
            "status" => Some(self.file(TurnKind::Status)),
            "item.json" => Some(self.file(TurnKind::Item)),
            "attempts" => Some(self.file(TurnKind::Attempts)),
            "answer" => Some(Entry::Stream(Arc::new(Answer {
                agents: Arc::clone(&self.agents),
                session: self.session.clone(),
                turn: self.number,
            }))),
            "progress" => Some(Entry::Stream(Arc::new(Progress {
                agents: Arc::clone(&self.agents),
                session: self.session.clone(),
                turn: Some(self.number),
            }))),
            _unknown => None,
        })
    }
}

#[derive(Clone, Copy)]
enum TurnKind {
    Input,
    Status,
    Item,
    Attempts,
}

struct TurnFile {
    agents: Arc<Agents>,
    session: String,
    number: usize,
    kind: TurnKind,
}

impl View for TurnFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        let item = turn_item(&self.agents, &self.session, self.number)?;
        match self.kind {
            TurnKind::Input => self.agents.read(|dispatch| {
                let mut input = Projection::new(dispatch)
                    .turn_input(&item)
                    .map_err(io::Error::other)?;
                if !input.ends_with('\n') {
                    input.push('\n');
                }
                Ok(input.into_bytes())
            }),
            TurnKind::Status => Ok(format!("{}\n", turn_status(&item)).into_bytes()),
            TurnKind::Item => document(&serde_json::to_value(&item).map_err(io::Error::other)?),
            TurnKind::Attempts => self.agents.read(|dispatch| {
                lines(dispatch.attempts_for(item.id()).map_err(io::Error::other)?)
            }),
        }
    }
}

/// A turn's state in the words `status` uses for a session.
fn turn_status(item: &QueueItem) -> &'static str {
    match item.status() {
        QueueItemStatus::Pending | QueueItemStatus::Available | QueueItemStatus::RetryScheduled => {
            "queued"
        }
        QueueItemStatus::Claimed => "running",
        QueueItemStatus::Completed => "completed",
        QueueItemStatus::Cancelled => "cancelled",
        QueueItemStatus::Failed | QueueItemStatus::DeadLettered | QueueItemStatus::Unhandled => {
            "failed"
        }
    }
}

/// `ctl`: one session-control request per line, `{"op":NAME,...}`, with the
/// runtime's reply as the answer.
struct Ctl {
    agents: Arc<Agents>,
    session: String,
}

impl Control for Ctl {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        self.write_with_trust(line, true)
    }

    fn write_with_trust(&self, line: &[u8], trusted: bool) -> io::Result<Vec<u8>> {
        let record: Map<String, Value> = match serde_json::from_slice(line) {
            Ok(Value::Object(record)) => record,
            Ok(_other) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a ctl line is one JSON object",
                ));
            }
            Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
        };
        let op = record
            .get("op")
            .and_then(Value::as_str)
            .filter(|op| OPS.contains(op))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("op must be one of {}", OPS.join(", ")),
                )
            })?
            .to_owned();
        let own = self.session == self.agents.session;
        if !trusted {
            if matches!(
                op.as_str(),
                "name" | "fork" | "bind" | "command" | "history_notice"
            ) {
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
        params.insert("id".to_owned(), json!(self.session));
        // Only a trusted frontend on a session's own ctl names what it runs as:
        // a first turn its agent, revision, and context, a later one a revision
        // or context of its own. A child or untrusted guest inherits from its
        // latest turn.
        for (field, value) in record {
            match field.as_str() {
                "op" | "id" | "action" | "origin" => {}
                "lease" if !trusted => {}
                "key" if op == "send" => {
                    params.insert("key".to_owned(), value);
                }
                "agent" | "revision_id" | "context" if !trusted || !own || op != "send" => {}
                _passed => {
                    params.insert(field, value);
                }
            }
        }
        if op == "send" {
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty());
            if text.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "send needs text",
                ));
            }
        }
        document(&self.agents.act_with_trust(params, trusted)?)
    }
}
