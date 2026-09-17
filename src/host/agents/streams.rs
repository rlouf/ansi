//! The files of a session that grow while they are read: `events`, the
//! journal with the run's observations interleaved, and `progress`, the
//! observations alone.

use std::io;
use std::sync::Arc;

use ansi_ninep::{Reader, Stream, Wake};
use serde_json::json;
use tokio::sync::broadcast;

use super::Agents;
use crate::host::runtime::AgentProgress;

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
                crate::host::observation::read_events(dispatch, Some(&session), after)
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
pub(super) struct Progress {
    pub(super) agents: Arc<Agents>,
    pub(super) session: String,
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
