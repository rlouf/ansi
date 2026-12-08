//! The files of a session that grow while they are read: `events`, the
//! journal with the run's observations interleaved; `progress`, the
//! observations alone, for the session or for one turn; and a turn's
//! `answer`, which a reader waits at until the answer is committed.

use std::io;
use std::sync::Arc;

use ansi_dispatch::{QueueItem, QueueItemStatus};
use ansi_ninep::{Reader, Stream, Wake};
use serde_json::json;
use tokio::sync::broadcast;

use super::Agents;
use crate::Projection;
use crate::runtime::AgentProgress;

/// `events`: the session's journal as it grows.
pub(super) struct Events {
    pub(super) agents: Arc<Agents>,
    pub(super) session: String,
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
                crate::observation::read_events(dispatch, Some(&session), after)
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

/// A subscription to the runtime's observations, kept to one session and,
/// when a turn is named, to that turn's queue item.
struct Observations {
    receiver: broadcast::Receiver<AgentProgress>,
    session: String,
    queue_item: Option<String>,
}

impl Observations {
    fn open(agents: &Agents, session: &str) -> Self {
        Self {
            receiver: agents.streams.progress.subscribe(),
            session: session.to_owned(),
            queue_item: None,
        }
    }

    /// Appends every observation that arrived since the last drain as a
    /// line, and one gap line for each stretch the reader was too slow for.
    /// Returns whether the runtime has stopped reporting for good.
    fn drain(&mut self, lines: &mut Vec<u8>) -> io::Result<bool> {
        loop {
            match self.receiver.try_recv() {
                Ok(update) => {
                    if update.session_id != self.session
                        || self
                            .queue_item
                            .as_ref()
                            .is_some_and(|item| *item != update.queue_item_id)
                    {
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
/// does not keep, from the moment the file is opened; under `turns/N/`,
/// what that turn alone reports.
pub(super) struct Progress {
    pub(super) agents: Arc<Agents>,
    pub(super) session: String,
    /// The turn, numbered from one, when the file is a turn's.
    pub(super) turn: Option<usize>,
}

impl Stream for Progress {
    fn open(&self) -> io::Result<Box<dyn Reader>> {
        let mut observations = Observations::open(&self.agents, &self.session);
        if let Some(number) = self.turn {
            let item = turn_item(&self.agents, &self.session, number)?;
            observations.queue_item = Some(item.id().as_str().to_owned());
        }
        Ok(Box::new(ProgressReader {
            observations,
            wake: self.agents.streams.wake.clone(),
            pending: Vec::new(),
        }))
    }
}

/// The queue item of turn `number` in `session`.
pub(super) fn turn_item(agents: &Agents, session: &str, number: usize) -> io::Result<QueueItem> {
    let session = session.to_owned();
    agents.read(move |dispatch| {
        Projection::new(dispatch)
            .turns(&session)
            .map_err(io::Error::other)?
            .into_iter()
            .nth(number.wrapping_sub(1))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such turn"))
    })
}

/// `turns/N/answer`: the turn's completed answer. A read waits until the
/// answer is committed; a turn that ends without one reads as empty.
pub(super) struct Answer {
    pub(super) agents: Arc<Agents>,
    pub(super) session: String,
    pub(super) turn: usize,
}

impl Stream for Answer {
    fn open(&self) -> io::Result<Box<dyn Reader>> {
        self.open_with_trust(true)
    }

    fn open_with_trust(&self, trusted: bool) -> io::Result<Box<dyn Reader>> {
        Ok(Box::new(AnswerReader {
            agents: Arc::clone(&self.agents),
            session: self.session.clone(),
            turn: self.turn,
            trusted,
        }))
    }
}

/// What a read that has nothing yet returns: `None`, so the client waits,
/// unless the wait could never end.
///
/// A session's own shell that reads a child's answer keeps its turn, and so
/// its delegated slot and its locks, while it reads. When the child needs
/// one of them to start, the read fails at once with a deadlock error
/// instead of lasting until the command times out. A frontend holds nothing
/// and always waits.
fn wait_or_refuse(agents: &Agents, target: &str, trusted: bool) -> io::Result<Option<Vec<u8>>> {
    if trusted || agents.root_session == target {
        return Ok(None);
    }
    match (agents.streams.dead_end)(&agents.root_session, target) {
        None => Ok(None),
        Some(reason) => Err(io::Error::new(
            io::ErrorKind::Deadlock,
            format!(
                "{target} cannot start while this turn waits for it: {reason}; end the turn \
                 on /events/wait --all '[{{\"children\": \"all\"}}]' instead"
            ),
        )),
    }
}

struct AnswerReader {
    agents: Arc<Agents>,
    session: String,
    turn: usize,
    /// Whether a frontend reads, which holds nothing a child could need.
    trusted: bool,
}

impl Reader for AnswerReader {
    fn read(&mut self, offset: u64, count: u32) -> io::Result<Option<Vec<u8>>> {
        let session = self.session.clone();
        let number = self.turn;
        let answer = self.agents.read(move |dispatch| {
            let projection = Projection::new(dispatch);
            let item = projection
                .turns(&session)
                .map_err(io::Error::other)?
                .into_iter()
                .nth(number.wrapping_sub(1))
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such turn"))?;
            let answer = match projection.turn_run(&item).map_err(io::Error::other)? {
                Some(run) => {
                    let events = projection.run_events(&run).map_err(io::Error::other)?;
                    crate::projection::completed_answer(&events)
                        .ok()
                        .flatten()
                        .map(str::to_owned)
                }
                None => None,
            };
            let over = matches!(
                item.status(),
                QueueItemStatus::Completed
                    | QueueItemStatus::Cancelled
                    | QueueItemStatus::Failed
                    | QueueItemStatus::DeadLettered
                    | QueueItemStatus::Unhandled
            );
            Ok(match (answer, over) {
                (Some(answer), _over) => Some(answer),
                (None, true) => Some(String::new()),
                (None, false) => None,
            })
        })?;
        let Some(answer) = answer else {
            return wait_or_refuse(&self.agents, &self.session, self.trusted);
        };
        let mut bytes = answer.into_bytes();
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let end = start.saturating_add(count as usize).min(bytes.len());
        Ok(Some(bytes[start..end].to_vec()))
    }

    fn wake(&self) -> Wake {
        self.agents.streams.wake.clone()
    }
}

/// `result`: the answer the session came to rest on. A read waits while the
/// session is running, queued or parked on a wait, so it follows a child
/// through every turn it takes, where `turns/N/answer` follows one.
pub(super) struct SessionResult {
    pub(super) agents: Arc<Agents>,
    pub(super) session: String,
}

impl Stream for SessionResult {
    fn open(&self) -> io::Result<Box<dyn Reader>> {
        self.open_with_trust(true)
    }

    fn open_with_trust(&self, trusted: bool) -> io::Result<Box<dyn Reader>> {
        Ok(Box::new(SessionResultReader {
            agents: Arc::clone(&self.agents),
            session: self.session.clone(),
            resolved: None,
            trusted,
        }))
    }
}

struct SessionResultReader {
    agents: Arc<Agents>,
    session: String,
    /// The answer, once the session was seen at rest. A reader keeps the one
    /// it found, so a result read in several pieces is one answer even when
    /// the session takes another turn between them.
    resolved: Option<Vec<u8>>,
    /// Whether a frontend reads, which holds nothing a child could need.
    trusted: bool,
}

impl Reader for SessionResultReader {
    fn read(&mut self, offset: u64, count: u32) -> io::Result<Option<Vec<u8>>> {
        if let Some(bytes) = &self.resolved {
            return Ok(Some(piece(bytes, offset, count)));
        }
        let session = self.session.clone();
        let answer = self.agents.read(move |dispatch| {
            let id = session
                .parse::<ansi_dispatch::SessionId>()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
            let status = dispatch.session_status(&id).map_err(io::Error::other)?;
            if status.status() != ansi_dispatch::SessionActivityStatus::Idle {
                return Ok(None);
            }
            let projection = Projection::new(dispatch);
            let Some(last) = projection
                .turns(&session)
                .map_err(io::Error::other)?
                .into_iter()
                .next_back()
            else {
                return Ok(Some(String::new()));
            };
            let answer = match projection.turn_run(&last).map_err(io::Error::other)? {
                Some(run) => {
                    let events = projection.run_events(&run).map_err(io::Error::other)?;
                    crate::projection::completed_answer(&events)
                        .ok()
                        .flatten()
                        .map(str::to_owned)
                }
                None => None,
            };
            Ok(Some(answer.unwrap_or_default()))
        })?;
        let Some(answer) = answer else {
            return wait_or_refuse(&self.agents, &self.session, self.trusted);
        };
        let mut bytes = answer.into_bytes();
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        let read = piece(&bytes, offset, count);
        self.resolved = Some(bytes);
        Ok(Some(read))
    }

    fn wake(&self) -> Wake {
        self.agents.streams.wake.clone()
    }
}

fn piece(bytes: &[u8], offset: u64, count: u32) -> Vec<u8> {
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let end = start.saturating_add(count as usize).min(bytes.len());
    bytes[start..end].to_vec()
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
