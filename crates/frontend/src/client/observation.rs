//! Reads bounded journal batches independently of frontend rendering.

use crate::journal_read::{JournalRead, ObservationContext, ObservationWindow};
use crate::projection::{Projection, recorded_output};
use ansi_interpreter::RecordedOutput;
use ansi_journal::{Event, EventFilter};
use std::collections::{BTreeMap, BTreeSet};
use std::io;

pub struct Events {
    pub events: Vec<Event>,
    pub next: u64,
}

pub fn read_events(
    dispatch: &dyn JournalRead,
    session: Option<&str>,
    after: u64,
) -> io::Result<Events> {
    let events = dispatch
        .list_events(&EventFilter {
            session_id: session.map(str::to_owned),
            after_cursor: Some(after),
            limit: Some(256),
            ..Default::default()
        })
        .map_err(io::Error::other)?;
    let mut next = after;
    for event in &events {
        next = event.cursor.unwrap_or(next);
    }
    Ok(Events { events, next })
}

/// One thing another frontend or a child did in an observed session.
pub enum Item {
    /// A message another frontend sent, with the turn it opened.
    Message {
        /// The turn the message opened.
        turn: usize,
        /// The message text.
        text: String,
    },
    /// Recorded output of a run this frontend did not start.
    Output(Vec<RecordedOutput>),
}

/// The items read from one session since the last acknowledged cursor.
pub struct Batch {
    /// The session the batch was read from.
    pub session: String,
    after: u64,
    /// The cursor to resume after once the batch is acknowledged.
    pub next: u64,
    /// The number the session's next turn will take.
    pub next_turn: u64,
    /// What happened, in journal order.
    pub items: Vec<Item>,
}

#[derive(Default)]
struct Position {
    cursor: u64,
    next_turn: u64,
}

/// Per-session cursors for a frontend observing sessions it did not drive.
#[derive(Default)]
pub struct Subscription {
    cursors: BTreeMap<String, Position>,
}

impl Subscription {
    /// Returns the number the session's next turn will take.
    #[must_use]
    pub fn next_turn(&self, session: &str) -> u64 {
        self.cursors
            .get(session)
            .map(|position| position.next_turn)
            .unwrap_or(1)
    }

    /// Reads what others did in `session` after the acknowledged cursor,
    /// skipping the turns `frontend` submitted itself.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the journal cannot be read.
    pub fn read(
        &self,
        dispatch: &dyn JournalRead,
        session: &str,
        frontend: &str,
    ) -> io::Result<Option<Batch>> {
        let after = self
            .cursors
            .get(session)
            .map(|position| position.cursor)
            .unwrap_or(0);
        let Events { events, next } = read_events(dispatch, Some(session), after)?;
        if events.is_empty() {
            return Ok(None);
        }
        let window = ObservationWindow {
            session: session.to_owned(),
            frontend: frontend.to_owned(),
            after,
            through: next,
        };
        let ObservationContext {
            numbers,
            next_turn,
            own_runs,
        } = match dispatch
            .observation_context(&window)
            .map_err(io::Error::other)?
        {
            Some(context) => context,
            None => individual_reads(dispatch, session, frontend)?,
        };
        let mut items = Vec::new();
        for event in events {
            if event
                .run_id
                .as_ref()
                .is_some_and(|id| own_runs.contains(id))
            {
                continue;
            }
            if event.event_type == ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED {
                if event
                    .payload
                    .get("context")
                    .and_then(|value| value.get("frontend_id"))
                    .and_then(serde_json::Value::as_str)
                    == Some(frontend)
                {
                    continue;
                }
                if let Some(text) = event
                    .payload
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                {
                    items.push(Item::Message {
                        turn: numbers.get(&event.id).copied().unwrap_or(1),
                        text: text.to_owned(),
                    });
                }
            }
            let output = recorded_output(&event);
            if !output.is_empty() {
                items.push(Item::Output(output));
            }
        }
        Ok(Some(Batch {
            session: session.to_owned(),
            after,
            next,
            next_turn,
            items,
        }))
    }

    /// Advances the session's cursor past `batch`.
    ///
    /// # Errors
    ///
    /// Returns an error when `batch` no longer follows the accepted cursor.
    pub fn acknowledge(&mut self, batch: &Batch) -> io::Result<()> {
        let cursor = self.cursors.entry(batch.session.clone()).or_default();
        if cursor.cursor != batch.after {
            return Err(io::Error::other(
                "observation batch no longer follows the accepted cursor",
            ));
        }
        cursor.cursor = batch.next;
        cursor.next_turn = batch.next_turn;
        Ok(())
    }
}

// Compatibility with a runtime that only exposes individual queue files.
fn individual_reads(
    dispatch: &dyn JournalRead,
    session: &str,
    frontend: &str,
) -> io::Result<ObservationContext> {
    let turns = Projection::new(dispatch)
        .turns(session)
        .map_err(io::Error::other)?;
    let next_turn = turns.len() as u64 + 1;
    let mut own_queues = BTreeSet::new();
    let mut own_runs = BTreeSet::new();
    let mut numbers = BTreeMap::new();
    for (index, item) in turns.iter().enumerate() {
        numbers.insert(item.event_id().to_owned(), index + 1);
        let event = dispatch
            .get_event(item.event_id())
            .map_err(io::Error::other)?;
        if let Some(event) = event
            && event
                .payload
                .get("context")
                .and_then(|context| context.get("frontend_id"))
                .and_then(serde_json::Value::as_str)
                == Some(frontend)
        {
            own_queues.insert(item.id().clone());
            if let Some(run) = event
                .payload
                .get("run_id")
                .and_then(serde_json::Value::as_str)
            {
                own_runs.insert(run.to_owned());
            }
        }
    }
    for attempt in dispatch.list_attempts().map_err(io::Error::other)? {
        if own_queues.contains(attempt.queue_item_id())
            && let Some(run) = attempt.run_id()
        {
            own_runs.insert(run.as_str().to_owned());
        }
    }
    Ok(ObservationContext {
        numbers,
        next_turn,
        own_runs,
    })
}

#[cfg(test)]
mod tests;
