//! One session's directory, the shape shared by `/agents/self`, every
//! child under `/agents`, and every `sessions/ID` at the root.
//!
//! `events` is the source; every other file is computed from the journal
//! when it is opened. `ctl` carries the runtime's session-control
//! vocabulary one line at a time, and the runtime judges each request as it
//! would from any client.

use std::io;
use std::sync::Arc;

use ansi_dispatch::{QueueItem, QueueItemStatus};
use ansi_ninep::{Control, Entry, Listing, View};
use serde_json::{Map, Value, json};

use super::streams::{Events, Progress};
use super::{Agents, AgentsListing};
use crate::host::Projection;
use crate::host::journal_read::JournalRead;
use crate::host::runtime_services::{
    Delegation, child_questions, delegations, incomplete_delegations, session_status,
};

/// The operations a session's `ctl` accepts, each the session-control
/// action of the same name.
const OPS: [&str; 7] = [
    "send",
    "cancel",
    "answer",
    "claim_input",
    "wait_on",
    "wait_off",
    "history_notice",
];

fn document(value: &Value) -> io::Result<Vec<u8>> {
    Ok(format!(
        "{}\n",
        serde_json::to_string_pretty(value).map_err(io::Error::other)?
    )
    .into_bytes())
}

fn lines<T: serde::Serialize>(items: impl IntoIterator<Item = T>) -> io::Result<Vec<u8>> {
    let mut text = Vec::new();
    for item in items {
        serde_json::to_writer(&mut text, &item).map_err(io::Error::other)?;
        text.push(b'\n');
    }
    Ok(text)
}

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
            "messages",
            "pending",
            "questions",
            "turns",
            "events",
            "progress",
            "agents",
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
            "messages" => Some(file(Kind::Messages)),
            "pending" => Some(file(Kind::Pending)),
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
            }))),
            // The session's own children, this same listing one level down.
            "agents" => Some(Entry::Directory(Arc::new(AgentsListing {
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
    Messages,
    Pending,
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
                                crate::host::projection::completed_answer(&events)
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

/// `turns/N/`: the turn's queue item and its attempts.
struct Turn {
    agents: Arc<Agents>,
    session: String,
    number: usize,
}

impl Turn {
    fn file(&self, attempts: bool) -> Entry {
        Entry::View(Arc::new(TurnFile {
            agents: Arc::clone(&self.agents),
            session: self.session.clone(),
            number: self.number,
            attempts,
        }))
    }
}

impl Listing for Turn {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(vec![
            ("item.json".to_owned(), self.file(false)),
            ("attempts".to_owned(), self.file(true)),
        ])
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        Ok(match name {
            "item.json" => Some(self.file(false)),
            "attempts" => Some(self.file(true)),
            _unknown => None,
        })
    }
}

struct TurnFile {
    agents: Arc<Agents>,
    session: String,
    number: usize,
    attempts: bool,
}

impl View for TurnFile {
    fn read(&self) -> io::Result<Vec<u8>> {
        let session = self.session.clone();
        let number = self.number;
        let attempts = self.attempts;
        self.agents.read(|dispatch| {
            let turns = Projection::new(dispatch)
                .turns(&session)
                .map_err(io::Error::other)?;
            let item = turns
                .get(number.wrapping_sub(1))
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such turn"))?;
            if attempts {
                lines(dispatch.attempts_for(item.id()).map_err(io::Error::other)?)
            } else {
                document(&serde_json::to_value(item).map_err(io::Error::other)?)
            }
        })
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
        let mut params = Map::new();
        params.insert("action".to_owned(), json!(op));
        params.insert("id".to_owned(), json!(self.session));
        // Only a session's own ctl names what it runs as: a first turn its
        // agent, revision, and context, a later one a revision or context of
        // its own. A child inherits from its latest turn.
        let own = self.session == self.agents.session;
        for (field, value) in record {
            match field.as_str() {
                "op" | "id" | "action" | "origin" => {}
                "key" if op == "send" => {
                    params.insert("key".to_owned(), value);
                }
                "agent" | "revision_id" | "context" if !own || op != "send" => {}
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
        document(&self.agents.act(params)?)
    }
}
