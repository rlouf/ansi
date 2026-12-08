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

impl Answer {
    fn reader(&self, lends: bool) -> Box<dyn Reader> {
        Box::new(AnswerReader {
            agents: Arc::clone(&self.agents),
            session: self.session.clone(),
            turn: self.turn,
            lends,
            parked: None,
            released: false,
        })
    }
}

impl Stream for Answer {
    fn open(&self) -> io::Result<Box<dyn Reader>> {
        Ok(self.reader(false))
    }

    /// A read from the session's own shell of another session's answer is
    /// how a turn waits for work it delegated, so the runtime is told while
    /// it waits. A trusted client watching the same file is not the turn.
    fn open_with_trust(&self, trusted: bool) -> io::Result<Box<dyn Reader>> {
        Ok(self.reader(!trusted && self.session != self.agents.root_session))
    }
}

/// Whether a turn in `status` will produce nothing more.
pub(crate) fn turn_is_over(status: QueueItemStatus) -> bool {
    matches!(
        status,
        QueueItemStatus::Completed
            | QueueItemStatus::Cancelled
            | QueueItemStatus::Failed
            | QueueItemStatus::DeadLettered
            | QueueItemStatus::Unhandled
    )
}

struct AnswerReader {
    agents: Arc<Agents>,
    session: String,
    turn: usize,
    /// Whether the runtime is told while this read waits, so the reading
    /// turn lends its lane slot and its locks to the work it waits for.
    lends: bool,
    /// This read among the parked ones, while it waits.
    parked: Option<u64>,
    /// Whether the read has returned part of the answer. What follows is the
    /// rest of the same answer and waits for nothing.
    released: bool,
}

impl AnswerReader {
    /// Waits, once the answer exists, until the reading turn holds its locks
    /// again: it gave them up so the awaited work could run, and must not go
    /// on without them. Returns whether the answer may be returned now.
    fn released(&mut self) -> bool {
        if !self.released {
            self.released = match self.parked {
                Some(id) => self.agents.streams.blocked.arrive(id),
                None => true,
            };
            if self.released {
                self.parked = None;
            }
        }
        self.released
    }
}

impl Reader for AnswerReader {
    fn read(&mut self, offset: u64, count: u32) -> io::Result<Option<Vec<u8>>> {
        let session = self.session.clone();
        let number = self.turn;
        let (answer, item) = self.agents.read(move |dispatch| {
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
            let answer = match (answer, turn_is_over(item.status())) {
                (Some(answer), _over) => Some(answer),
                (None, true) => Some(String::new()),
                (None, false) => None,
            };
            Ok((answer, item.id().as_str().to_owned()))
        })?;
        let Some(answer) = answer else {
            if self.lends && self.parked.is_none() {
                self.parked = Some(self.agents.streams.blocked.park(
                    &self.agents.root_session,
                    &self.session,
                    &item,
                ));
            }
            return Ok(None);
        };
        if !self.released() {
            return Ok(None);
        }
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

impl Drop for AnswerReader {
    fn drop(&mut self) {
        if let Some(id) = self.parked.take() {
            self.agents.streams.blocked.unpark(id);
        }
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
