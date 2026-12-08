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
    match event.payload.get("through") {
        None | Some(Value::Null) => {}
        Some(Value::String(through)) => {
            if let Some(cursor) = cursor_of(connection, through)? {
                connection
                    .execute(
                        "UPDATE watches SET from_cursor = MAX(from_cursor, ?1)
                         WHERE session_id = ?2 AND status = 'active'",
                        params![cursor, session_id],
                    )
                    .map_err(|database| database_error("advance watches", database))?;
            }
        }
        Some(_) => return Err(invalid_lifecycle(event, "through")),
    }
    advance_watches(connection, &session_id, position(event)?)
}

/// The journal position of an event that is being projected.
fn position(event: &Event) -> Result<u64, DispatchError> {
    event
        .cursor
        .ok_or_else(|| invalid_lifecycle(event, "cursor"))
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
    consume(connection, session_id, ids)?;
    advance_watches(connection, session_id, position(event)?)
}

/// Moves the watches of a session forward when one of its turns ends.
pub(in crate::sqlite) fn turn_ended(
    connection: &Connection,
    session_id: &str,
    event: &Event,
) -> Result<(), DispatchError> {
    if !watching(connection, session_id)? {
        return Ok(());
    }
    advance_watches(connection, session_id, position(event)?)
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

/// How many journal entries one read of the journal takes at a time.
const PAGE: usize = 256;

/// Visits the journal entries of `event_type` after `after` and, when
/// `before` is given, before it, oldest first, until `visit` says to stop.
/// The journal is read a page at a time, so a visit that stops early reads
/// little.
fn scan(
    connection: &Connection,
    event_type: &str,
    mut after: u64,
    before: Option<u64>,
    mut visit: impl FnMut(Event) -> bool,
) -> Result<(), DispatchError> {
    loop {
        let entries = load_entries_matching(
            connection,
            &EventFilter {
                event_type: Some(event_type.to_owned()),
                after_cursor: Some(after),
                before_cursor: before,
                limit: Some(PAGE),
                ..EventFilter::default()
            },
        )?;
        let full = entries.len() == PAGE;
        for entry in entries {
            after = entry.event.cursor.unwrap_or(after);
            if !visit(entry.event) {
                return Ok(());
            }
        }
        if !full {
            return Ok(());
        }
    }
}

/// The mail `watches` hold for `session_id` after `after`, oldest first:
/// every journaled event one of them catches and the session has not
/// consumed. At most `limit` messages are returned; the flag says whether
/// there are more.
///
/// Each watch is read from where it listens, so a read costs what the
/// session has not consumed yet, not what the journal holds.
pub(in crate::sqlite) fn mail_of_watches(
    connection: &Connection,
    session_id: &SessionId,
    watches: &[Watch],
    after: u64,
    limit: usize,
) -> Result<(Vec<MailMessage>, bool), DispatchError> {
    if watches.is_empty() {
        return Ok((Vec::new(), false));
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
    let mut more = false;
    for (event_type, from) in earliest {
        // The oldest messages overall are among the oldest of each type, so
        // each type is read until it has given one more than the limit.
        let mut found = 0_usize;
        scan(connection, event_type, from.max(after), None, |event| {
            if consumed.contains(&event.id) {
                return true;
            }
            let catching: Vec<String> = watches
                .iter()
                .filter(|watch| watch_accepts(watch, &event))
                .map(|watch| watch.handle.clone())
                .collect();
            if catching.is_empty() {
                return true;
            }
            if found == limit {
                more = true;
                return false;
            }
            found += 1;
            mail.push(MailMessage {
                event,
                watches: catching,
            });
            true
        })?;
    }
    mail.sort_by_key(|message| message.event.cursor);
    if mail.len() > limit {
        mail.truncate(limit);
        more = true;
    }
    Ok((mail, more))
}

/// Moves the watches of `session_id` past everything before `upto` that is
/// not their mail any more: events they do not catch, and events the session
/// consumed. A watch stops just before the oldest message it still holds.
///
/// It runs when the session consumes mail and when one of its turns ends, so
/// reading a mailbox costs what is pending, not what the journal has
/// gathered since the watch was added. `upto` is the position of the event
/// being projected: only what the journal held before it is looked at, which
/// keeps a replay identical.
pub(in crate::sqlite) fn advance_watches(
    connection: &Connection,
    session_id: &str,
    upto: u64,
) -> Result<(), DispatchError> {
    let Ok(session) = SessionId::from_str(session_id) else {
        return Ok(());
    };
    let watches = active_watches(connection, &session)?;
    if watches.is_empty() {
        return Ok(());
    }
    let consumed = consumed_events(connection, &session)?;
    for watch in &watches {
        let mut clear_to = upto.saturating_sub(1);
        scan(
            connection,
            &watch.event_type,
            watch.from_cursor,
            Some(upto),
            |event| {
                if consumed.contains(&event.id) || !watch_accepts(watch, &event) {
                    return true;
                }
                clear_to = event.cursor.unwrap_or(upto).saturating_sub(1);
                false
            },
        )?;
        if clear_to > watch.from_cursor {
            connection
                .execute(
                    "UPDATE watches SET from_cursor = ?1 WHERE handle = ?2",
                    params![i64::try_from(clear_to).unwrap_or(i64::MAX), watch.handle],
                )
                .map_err(|database| database_error("advance watch", database))?;
        }
    }
    forget_consumed_before_every_watch(connection, session_id)
}
