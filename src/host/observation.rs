//! Reads bounded journal batches independently of frontend rendering.

use super::journal_read::JournalRead;
use super::projection::{Projection, recorded_output};
use crate::interpreter::RecordedOutput;
use ansi_journal::{Event, EventFilter};
use std::collections::{BTreeMap, BTreeSet};
use std::io;

pub(crate) struct Events {
    pub(crate) events: Vec<Event>,
    pub(crate) next: u64,
}

pub(crate) fn read_events(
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

#[cfg(test)]
mod tests {
    use super::*;
    use ansi_dispatch::Dispatch;
    use ansi_journal::DraftEvent;
    use serde_json::json;

    fn append(dispatch: &mut Dispatch, session: &str, number: usize) {
        dispatch
            .append_trusted_event(Event::from_draft(
                &format!("{session}-{number}"),
                number as i64,
                DraftEvent {
                    event_type: super::super::projection::MODEL_CALL_EVENT.into(),
                    source: "test".into(),
                    payload: json!({"content":format!("message {number}")})
                        .as_object()
                        .unwrap()
                        .clone(),
                    idempotency_key: None,
                    caused_by: None,
                    session_id: Some(session.into()),
                    run_id: None,
                    turn_id: None,
                },
            ))
            .unwrap();
    }

    #[test]
    fn bounded_replay_advances_only_after_acceptance() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        for number in 0..300 {
            append(&mut dispatch, "first", number);
        }
        let mut subscription = Subscription::default();
        let batch = subscription
            .read(&dispatch, "first", "observer")
            .unwrap()
            .unwrap();
        assert_eq!(batch.items.len(), 256);
        let retry = subscription
            .read(&dispatch, "first", "observer")
            .unwrap()
            .unwrap();
        assert_eq!(retry.next, batch.next);
        subscription.acknowledge(&batch).unwrap();
        assert!(subscription.acknowledge(&retry).is_err());
        let tail = subscription
            .read(&dispatch, "first", "observer")
            .unwrap()
            .unwrap();
        assert_eq!(tail.items.len(), 44);
        subscription.acknowledge(&tail).unwrap();
        assert!(
            subscription
                .read(&dispatch, "first", "observer")
                .unwrap()
                .is_none()
        );
        append(&mut dispatch, "first", 300);
        assert_eq!(
            read_events(&dispatch, Some("first"), tail.next)
                .unwrap()
                .events
                .len(),
            1
        );
    }

    #[test]
    fn switching_sessions_does_not_accept_an_undelivered_batch() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        append(&mut dispatch, "first", 1);
        append(&mut dispatch, "second", 1);
        let mut subscription = Subscription::default();
        let first = subscription
            .read(&dispatch, "first", "observer")
            .unwrap()
            .unwrap();
        let second = subscription
            .read(&dispatch, "second", "observer")
            .unwrap()
            .unwrap();
        subscription.acknowledge(&second).unwrap();
        assert!(
            subscription
                .read(&dispatch, "second", "observer")
                .unwrap()
                .is_none()
        );
        let retry = subscription
            .read(&dispatch, "first", "observer")
            .unwrap()
            .unwrap();
        assert_eq!(first.next, retry.next);
        subscription.acknowledge(&retry).unwrap();
        assert!(
            subscription
                .read(&dispatch, "first", "observer")
                .unwrap()
                .is_none()
        );
    }
}
