//! Standing watches and the mail they hold.
//!
//! A watch is durable; the mailbox is not stored. A session's mail is what
//! the journal holds after each of its watches began listening, less what
//! the session consumed. Only the watches and the consumed messages are
//! projected, so a rebuild replays three small events and reads the rest
//! from the journal it already has.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use ansi_journal::{Event, EventFilter};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::dispatch::{MailMessage, Watch};
use crate::identity::{QueueItemId, SessionId};
use crate::sqlite::journal::load_entries_matching;
use crate::sqlite::{
    DispatchError, corrupt_projection, database_error, invalid_lifecycle, required_payload_object,
    required_runtime_id,
};

/// How many standing watches one session may hold at a time.
pub const MAX_WATCHES: usize = 16;

pub(in crate::sqlite) fn index_watch(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    match event.event_type.as_str() {
        "runtime.watch.added" => index_watch_added(connection, event),
        "runtime.watch.removed" => index_watch_removed(connection, event),
        _ => Err(invalid_lifecycle(event, "event_type")),
    }
}

fn index_watch_added(connection: &Connection, event: &Event) -> Result<(), DispatchError> {
    let handle = required_runtime_id(event, "handle")?;
    let agent_id = required_runtime_id(event, "agent_id")?;
    let session_id = owning_session(event)?;
    let event_type = required_runtime_id(event, "event_type")?;
    if event_type.starts_with("runtime.") || event_type == crate::dispatch::MAILBOX_ARM {
        return Err(invalid_lifecycle(event, "event_type"));
    }
    let fields = required_payload_object(event, "fields")?;
    let fields_json =
        serde_json::to_string(&fields).map_err(|_error| invalid_lifecycle(event, "fields"))?;
    let where_json = match event.payload.get("where") {
        None => "{}".to_owned(),
        Some(Value::Object(filter)) => {
            crate::routing::validate_payload_filter(filter)
                .map_err(|_error| invalid_lifecycle(event, "where"))?;
            serde_json::to_string(filter).map_err(|_error| invalid_lifecycle(event, "where"))?
        }
        Some(_) => return Err(invalid_lifecycle(event, "where")),
    };
    let source_queue_item_id = required_runtime_id(event, "source_queue_item_id")?;
    QueueItemId::from_str(&source_queue_item_id)
        .map_err(|_error| invalid_lifecycle(event, "source_queue_item_id"))?;
    let created_cursor = event
        .cursor
        .and_then(|cursor| i64::try_from(cursor).ok())
        .ok_or_else(|| invalid_lifecycle(event, "cursor"))?;
    let from_cursor = event
        .payload
        .get("from_cursor")
        .and_then(Value::as_i64)
        .filter(|from| (0..=created_cursor).contains(from))
        .ok_or_else(|| invalid_lifecycle(event, "from_cursor"))?;
    let held: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM watches WHERE session_id = ?1 AND status = 'active'",
            params![session_id],
            |row| row.get(0),
        )
        .map_err(|database| database_error("count watches", database))?;
    if usize::try_from(held).unwrap_or(usize::MAX) >= MAX_WATCHES {
        return Err(invalid_lifecycle(event, "handle"));
    }
    connection
        .execute(
            "INSERT INTO watches (
                handle, agent_id, session_id, event_type, fields_json, where_json,
                from_cursor, created_cursor, created_event_id, status, updated_at,
                source_run_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'active', ?10, ?11)",
            params![
                handle,
                agent_id,
                session_id,
                event_type,
                fields_json,
                where_json,
                from_cursor,
                created_cursor,
                &event.id,
                event.timestamp_ms,
                &event.run_id,
            ],
        )
        .map_err(|database| database_error("project watch", database))?;
    Ok(())
}

fn index_watch_removed(connection: &Connection, event: &Event) -> Result<(), DispatchError> {
    let handle = required_runtime_id(event, "handle")?;
    let session_id = owning_session(event)?;
    let changed = connection
        .execute(
            "UPDATE watches
             SET status = 'removed', removed_event_id = ?1, updated_at = ?2
             WHERE handle = ?3 AND session_id = ?4 AND status = 'active'",
            params![&event.id, event.timestamp_ms, handle, session_id],
        )
        .map_err(|database| database_error("project watch removal", database))?;
    if changed != 1 {
        return Err(invalid_lifecycle(event, "handle"));
    }
    forget_consumed_before_every_watch(connection, &session_id)
}

/// Projects `runtime.mailbox.consumed`: the messages a turn acknowledged.
///
/// Each of `event_ids` is consumed on its own. `through` consumes its event
/// and every message before it, by moving the session's watches past it. An
/// identifier the journal does not hold names no message and is skipped.
pub(in crate::sqlite) fn index_mailbox_consumed(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    let session_id = owning_session(event)?;
    let Some(Value::Array(event_ids)) = event.payload.get("event_ids") else {
        return Err(invalid_lifecycle(event, "event_ids"));
    };
    let mut ids = Vec::new();
    for event_id in event_ids {
        let Some(event_id) = event_id.as_str() else {
            return Err(invalid_lifecycle(event, "event_ids"));
        };
        ids.push(event_id);
    }
    consume(connection, &session_id, ids)?;
    let through = match event.payload.get("through") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::String(through)) => through,
        Some(_) => return Err(invalid_lifecycle(event, "through")),
    };
    let Some(cursor) = cursor_of(connection, through)? else {
        return Ok(());
    };
    connection
        .execute(
            "UPDATE watches SET from_cursor = MAX(from_cursor, ?1)
             WHERE session_id = ?2 AND status = 'active'",
            params![cursor, session_id],
        )
        .map_err(|database| database_error("advance watches", database))?;
    forget_consumed_before_every_watch(connection, &session_id)
}

/// Marks the events a resumed wait handed to its session as consumed, when
/// the session holds watches: what a wait delivers leaves the mailbox.
pub(in crate::sqlite) fn consume_delivered(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    let Some(session_id) = event.payload.get("session_id").and_then(Value::as_str) else {
        return Ok(());
    };
    if !watching(connection, session_id)? {
        return Ok(());
    }
    let mut ids: Vec<&str> = event
        .payload
        .get("matched_event_id")
        .and_then(Value::as_str)
        .into_iter()
        .collect();
    if let Some(Value::Array(messages)) = event.payload.get("messages") {
        ids.extend(
            messages
                .iter()
                .filter_map(|message| message.get("event_id").and_then(Value::as_str)),
        );
    }
    consume(connection, session_id, ids)
}

/// Marks the input of a turn queued for `session_id` as consumed, when the
/// session holds watches: an event that starts a turn is not also its mail.
pub(in crate::sqlite) fn consume_input(
    connection: &Connection,
    session_id: &str,
    event_id: &str,
) -> Result<(), DispatchError> {
    if watching(connection, session_id)? {
        consume(connection, session_id, [event_id])?;
    }
    Ok(())
}

fn watching(connection: &Connection, session_id: &str) -> Result<bool, DispatchError> {
    connection
        .query_row(
            "SELECT EXISTS (
                SELECT 1 FROM watches WHERE session_id = ?1 AND status = 'active'
             )",
            params![session_id],
            |row| row.get(0),
        )
        .map_err(|database| database_error("read watches of session", database))
}

fn consume<'a>(
    connection: &Connection,
    session_id: &str,
    event_ids: impl IntoIterator<Item = &'a str>,
) -> Result<(), DispatchError> {
    for event_id in event_ids {
        connection
            .execute(
                "INSERT OR IGNORE INTO mail_consumed (session_id, event_id, cursor)
                 SELECT ?1, event_id, cursor FROM journal_entries WHERE event_id = ?2",
                params![session_id, event_id],
            )
            .map_err(|database| database_error("project consumed message", database))?;
    }
    Ok(())
}

/// Drops the consumed marks no watch of the session can reach any more.
fn forget_consumed_before_every_watch(
    connection: &Connection,
    session_id: &str,
) -> Result<(), DispatchError> {
    connection
        .execute(
            "DELETE FROM mail_consumed
             WHERE session_id = ?1
               AND cursor <= COALESCE(
                   (SELECT MIN(from_cursor) FROM watches
                    WHERE session_id = ?1 AND status = 'active'),
                   9223372036854775807
               )",
            params![session_id],
        )
        .map_err(|database| database_error("forget consumed messages", database))?;
    Ok(())
}

fn cursor_of(connection: &Connection, event_id: &str) -> Result<Option<i64>, DispatchError> {
    connection
        .query_row(
            "SELECT cursor FROM journal_entries WHERE event_id = ?1",
            params![event_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|database| database_error("read message position", database))
}

/// The session a watch or mailbox event is about: the one its payload names,
/// which must be the one the event belongs to.
fn owning_session(event: &Event) -> Result<String, DispatchError> {
    let session_id = required_runtime_id(event, "session_id")?;
    SessionId::from_str(&session_id).map_err(|_error| invalid_lifecycle(event, "session_id"))?;
    if event.session_id.as_deref() != Some(session_id.as_str()) {
        return Err(invalid_lifecycle(event, "session_id"));
    }
    Ok(session_id)
}

/// The active watches of `session_id`, oldest first.
pub(in crate::sqlite) fn active_watches(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Vec<Watch>, DispatchError> {
    let mut statement = connection
        .prepare(
            "SELECT handle, agent_id, event_type, fields_json, where_json, from_cursor,
                    created_event_id, created_cursor, source_run_id
             FROM watches
             WHERE session_id = ?1 AND status = 'active'
             ORDER BY created_cursor ASC, handle ASC",
        )
        .map_err(|database| database_error("prepare watch read", database))?;
    let rows = statement
        .query_map(params![session_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })
        .map_err(|database| database_error("read watches", database))?;
    let mut watches = Vec::new();
    for row in rows {
        let (
            handle,
            agent_id,
            event_type,
            fields_json,
            where_json,
            from_cursor,
            created_event_id,
            created_cursor,
            source_run_id,
        ) = row.map_err(|database| database_error("read watch", database))?;
        let fields = match serde_json::from_str(&fields_json) {
            Ok(Value::Object(fields)) => fields,
            _ => return Err(corrupt_projection("watches", "fields_json")),
        };
        let filter = match serde_json::from_str(&where_json) {
            Ok(Value::Object(filter)) => filter,
            _ => return Err(corrupt_projection("watches", "where_json")),
        };
        watches.push(Watch {
            handle,
            agent_id,
            session_id: session_id.clone(),
            event_type,
            fields,
            filter,
            from_cursor: u64::try_from(from_cursor)
                .map_err(|_error| corrupt_projection("watches", "from_cursor"))?,
            created_event_id,
            created_cursor: u64::try_from(created_cursor)
                .map_err(|_error| corrupt_projection("watches", "created_cursor"))?,
            source_run_id,
        });
    }
    Ok(watches)
}

/// Something that listens to the journal for a session: an arm of a wait,
/// or a standing watch.
pub(in crate::sqlite) struct Listener<'a> {
    /// The position it listens after.
    pub(in crate::sqlite) from: u64,
    /// The position it was journaled at.
    pub(in crate::sqlite) created: u64,
    /// The run of the turn that created it, when that turn had one.
    pub(in crate::sqlite) run: Option<&'a str>,
    /// The session it listens for.
    pub(in crate::sqlite) session: &'a str,
}

impl Listener<'_> {
    /// Whether `event` lies where the listener hears it. This is the one
    /// rule for a session's own events, for waits and watches alike.
    ///
    /// An event counts when it lies after the position the listener listens
    /// from. An event the listener's own turn wrote counts only once the
    /// listener exists: what a turn publishes before it starts listening is
    /// not its own answer, and what it schedules for later is. The turn is
    /// told by its run; a listener recorded without one, by its session. An
    /// event that is not journaled yet is about to be, after everything
    /// else.
    pub(in crate::sqlite) fn hears(&self, event: &Event) -> bool {
        let Some(cursor) = event.cursor else {
            return true;
        };
        let own = match self.run {
            Some(run) => event.run_id.as_deref() == Some(run),
            None => event.session_id.as_deref() == Some(self.session),
        };
        cursor
            > if own {
                self.created.max(self.from)
            } else {
                self.from
            }
    }
}

/// Whether `watch` catches `event`: the event has the watch's type, every
/// authored field and every `where` predicate, and the watch hears it.
pub(in crate::sqlite) fn watch_accepts(watch: &Watch, event: &Event) -> bool {
    let listener = Listener {
        from: watch.from_cursor,
        created: watch.created_cursor,
        run: watch.source_run_id.as_deref(),
        session: watch.session_id.as_str(),
    };
    event.event_type == watch.event_type
        && listener.hears(event)
        && watch
            .fields
            .iter()
            .all(|(key, value)| event.payload.get(key) == Some(value))
        && crate::routing::payload_matches_where(&event.payload, &watch.filter)
}

/// The events `session_id` has consumed and a watch could still reach.
pub(in crate::sqlite) fn consumed_events(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<BTreeSet<String>, DispatchError> {
    let mut statement = connection
        .prepare("SELECT event_id FROM mail_consumed WHERE session_id = ?1")
        .map_err(|database| database_error("prepare consumed read", database))?;
    let rows = statement
        .query_map(params![session_id.as_str()], |row| row.get::<_, String>(0))
        .map_err(|database| database_error("read consumed messages", database))?;
    let mut consumed = BTreeSet::new();
    for row in rows {
        consumed.insert(row.map_err(|database| database_error("read consumed message", database))?);
    }
    Ok(consumed)
}

/// The mail `watches` hold for `session_id`, oldest first: every journaled
/// event one of them catches and the session has not consumed.
pub(in crate::sqlite) fn mail_of_watches(
    connection: &Connection,
    session_id: &SessionId,
    watches: &[Watch],
) -> Result<Vec<MailMessage>, DispatchError> {
    if watches.is_empty() {
        return Ok(Vec::new());
    }
    let consumed = consumed_events(connection, session_id)?;
    let mut earliest: BTreeMap<&str, u64> = BTreeMap::new();
    for watch in watches {
        earliest
            .entry(watch.event_type.as_str())
            .and_modify(|from| *from = (*from).min(watch.from_cursor))
            .or_insert(watch.from_cursor);
    }
    let mut mail = Vec::new();
    for (event_type, after) in earliest {
        let entries = load_entries_matching(
            connection,
            &EventFilter {
                event_type: Some(event_type.to_owned()),
                after_cursor: Some(after),
                ..EventFilter::default()
            },
        )?;
        for entry in entries {
            if consumed.contains(&entry.event.id) {
                continue;
            }
            let catching: Vec<String> = watches
                .iter()
                .filter(|watch| watch_accepts(watch, &entry.event))
                .map(|watch| watch.handle.clone())
                .collect();
            if !catching.is_empty() {
                mail.push(MailMessage {
                    event: entry.event,
                    watches: catching,
                });
            }
        }
    }
    mail.sort_by_key(|message| message.event.cursor);
    Ok(mail)
}
