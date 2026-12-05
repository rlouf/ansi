//! Reading a session's growing files from a thread of their own.
//!
//! A read at the end of `events` parks until the next line is committed or
//! observed, so the backend follows it on a thread and takes parsed lines
//! from a channel; dropping the follower interrupts the parked read, which
//! is how the thread ends.

use ansi_journal::Event;
use serde_json::Value;

use crate::AgentProgress;

pub(super) use ansi_client::{Follower, follow};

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
