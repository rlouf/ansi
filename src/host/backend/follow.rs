//! Reading a session's growing files from a thread of their own.
//!
//! A read at the end of `events` parks until the next line is committed or
//! observed, so the backend follows it on a thread and takes parsed lines
//! from a channel; dropping the follower interrupts the parked read, which
//! is how the thread ends.

use std::path::Path;
use std::sync::mpsc;
use std::thread;

use ansi_journal::Event;
use ansi_ninep::{Client, Interrupter};
use serde_json::Value;

use super::BackendError;
use crate::host::AgentProgress;

/// One line of a session's `events` file.
#[allow(clippy::large_enum_variant)]
pub(super) enum Line {
    /// A committed event, with its cursor.
    Event(Event),
    /// A transient observation of a running turn, interleaved in order.
    Observation(AgentProgress),
    /// The server dropped observations the reader was too slow for.
    Gap,
}

pub(super) fn parse_line(line: &[u8]) -> Option<Line> {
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
pub(super) struct Follower<T> {
    pub(super) items: mpsc::Receiver<T>,
    pub(super) interrupt: Interrupter,
}

impl<T> Drop for Follower<T> {
    fn drop(&mut self) {
        self.interrupt.interrupt();
    }
}

/// Follows `path` in `session`'s directory from `offset`. When `advance` is
/// set the offset moves by the bytes read, as a journal is read; otherwise
/// every read is at the same offset, as a transient file is.
pub(super) fn follow<T: Send + 'static>(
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
