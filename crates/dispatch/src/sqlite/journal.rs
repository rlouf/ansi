//! Appends events to the hash-chained journal and reads them back.
//!
//! Every write in the store goes through these appends, which keep each
//! lifecycle event idempotent and indexed into projections in one transaction.

use std::collections::HashSet;

use ansi_journal::{
    AppendError, AppendOutcome, Event, EventFilter, HeadExpectation, JournalEntry,
    VerificationReport, canonical_payload, payload_address, verify,
};
use ansi_substrate::Hash;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde_json::{Map, Value};

use super::projection::index_event;
use super::{Dispatch, DispatchError, database_error};
use crate::dispatch::RuntimeEventIdentity;

const ENTRY_COLUMNS: &str = "cursor, event_id, event_type, source, payload_bytes, \
    payload_address, idempotency_key, caused_by, session_id, run_id, turn_id, \
    timestamp_ms, previous_address, entry_address";

impl Dispatch {
    /// Appends an event or resolves its id-first duplicate atomically.
    ///
    /// An id duplicate must match the retained payload address; a divergent
    /// candidate fails instead of silently resolving. An idempotency-key
    /// duplicate is never compared, matching journal-v0 retry semantics.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] for invalid new events, storage failures, or
    /// corrupted retained journal rows.
    pub fn append_trusted_event(&mut self, event: Event) -> Result<AppendOutcome, DispatchError> {
        validate_event_identity(&event)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| database_error("begin journal append", error))?;
        let outcome = append_in_transaction(&transaction, event)?;
        if outcome.inserted {
            index_event(&transaction, &outcome.event)?;
        }
        transaction
            .commit()
            .map_err(|error| database_error("commit journal append", error))?;
        Ok(outcome)
    }

    /// Accepts one externally authored event and creates its pending work item.
    ///
    /// Journal insertion and queue projection share one immediate transaction.
    /// An id or idempotency-key duplicate returns the retained event without
    /// creating duplicate work.
    ///
    /// A queue item id joins its event id and agent id with `_`, so a new id
    /// that extends a retained one by `_` (or is extended by one) could name
    /// the same queue item as the other's routed work, and one of them would
    /// silently never run. Such an id is refused.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError::ReservedRuntimeEvent`] for `runtime.*` input,
    /// [`DispatchError::IngressEventIdOverlaps`] for an overlapping new id, or
    /// another [`DispatchError`] when append or projection fails.
    pub fn ingest_event(&mut self, event: Event) -> Result<AppendOutcome, DispatchError> {
        if event.event_type.starts_with("runtime.") {
            return Err(DispatchError::ReservedRuntimeEvent {
                event_type: event.event_type,
            });
        }
        validate_event_identity(&event)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| database_error("begin ingress append", error))?;
        if entry_by_field(&transaction, "event_id", &event.id)?.is_none()
            && let Some(existing_event_id) = overlapping_event_id(&transaction, &event.id)?
        {
            return Err(DispatchError::IngressEventIdOverlaps {
                event_id: event.id,
                existing_event_id,
            });
        }
        let outcome = append_in_transaction(&transaction, event)?;
        if outcome.inserted {
            index_event(&transaction, &outcome.event)?;
        }
        transaction
            .commit()
            .map_err(|error| database_error("commit ingress append", error))?;
        Ok(outcome)
    }

    /// Returns the newest journal cursor, or zero for an empty journal.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] if the cursor cannot be read.
    pub fn journal_cursor(&self) -> Result<u64, DispatchError> {
        journal_head_cursor(&self.connection)
    }

    /// Returns the final retained entry address, or `None` for an empty journal.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the last entry cannot be read or its
    /// stored address is malformed.
    pub fn head(&self) -> Result<Option<Hash>, DispatchError> {
        let anchor = last_entry_anchor(&self.connection)?;
        Ok(anchor.map(|(_cursor, address)| address))
    }

    /// Returns one exact durable event by opaque id.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the row cannot be read as a complete
    /// journal-v0 entry.
    pub fn get_event(&self, event_id: &str) -> Result<Option<Event>, DispatchError> {
        let entry = entry_by_field(&self.connection, "event_id", event_id)?;
        Ok(entry.map(|entry| entry.event))
    }

    /// Finds the retained event by the same unique key used during append.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] if the journal row cannot be read or decoded.
    pub fn event_by_idempotency_key(&self, key: &str) -> Result<Option<Event>, DispatchError> {
        let entry = entry_by_field(&self.connection, "idempotency_key", key)?;
        Ok(entry.map(|entry| entry.event))
    }

    /// Returns cursor-ordered events matching every populated filter field.
    ///
    /// Literal prefix matching uses an exact UTF-8 byte range in SQL (matching
    /// SQLite's binary collation) and is double-checked in Rust so wildcard or
    /// case-folding rules never alter journal-v0 behavior.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when any retained entry is malformed or a
    /// database read fails.
    pub fn list_events(&self, filter: &EventFilter) -> Result<Vec<Event>, DispatchError> {
        if filter.limit == Some(0) {
            return Ok(Vec::new());
        }
        let entries = load_entries_matching(&self.connection, filter)?;
        let mut events = Vec::new();
        for entry in entries {
            if !event_matches(&entry.event, filter) {
                continue;
            }
            events.push(entry.event);
            if filter.limit == Some(events.len()) {
                break;
            }
        }
        Ok(events)
    }

    /// Lists delegated session requests, including legacy jobs, in cursor order.
    /// Filter before decoding unrelated messages, just as queue lane selection does.
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a selected entry is malformed.
    pub fn delegated_requests(&self) -> Result<Vec<Event>, DispatchError> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM journal_entries
             WHERE event_type = ?1
               AND json_extract(CAST(payload_bytes AS TEXT), '$.context.mode') IN ('job', 'delegated')
             ORDER BY cursor"
        );
        let read = |error| database_error("read delegated requests", error);
        let mut stmt = self.connection.prepare(&sql).map_err(read)?;
        let rows = stmt
            .query_map(
                [crate::event_types::SESSION_MESSAGE_REQUESTED],
                StoredEntry::from_row,
            )
            .map_err(read)?;
        rows.map(|row| Ok(row.map_err(read)?.into_entry()?.event))
            .collect()
    }

    /// Lists the non-runtime events in one session before an exclusive
    /// cursor, in journal order. Timeline and context projections never
    /// consume runtime lifecycle facts, so omit them before decoding JSON.
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a selected entry is malformed.
    pub fn list_session_history(
        &self,
        session_id: &str,
        before: Option<u64>,
    ) -> Result<Vec<Event>, DispatchError> {
        self.list_session_history_range(session_id, 0, before)
    }

    /// Lists non-runtime facts for one session in the half-open cursor range
    /// `[from, before)`. An absent upper bound includes the current head.
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a selected entry is malformed.
    pub fn list_session_history_range(
        &self,
        session_id: &str,
        from: u64,
        before: Option<u64>,
    ) -> Result<Vec<Event>, DispatchError> {
        if before.is_some_and(|end| from >= end) {
            return Ok(Vec::new());
        }
        let Ok(from) = i64::try_from(from) else {
            return Ok(Vec::new());
        };
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM journal_entries
             WHERE session_id = ?1 AND cursor >= ?2 AND cursor <= ?3 AND event_type NOT GLOB ?4
             ORDER BY cursor"
        );
        let through = before
            .and_then(|cursor| i64::try_from(cursor.saturating_sub(1)).ok())
            .unwrap_or(i64::MAX);
        let runtime = format!("{}*", ansi_protocol::event_types::RUNTIME_EVENT_PREFIX);
        let read = |error| database_error("read session history", error);
        let mut stmt = self.connection.prepare(&sql).map_err(read)?;
        let rows = stmt
            .query_map(
                params![session_id, from, through, runtime],
                StoredEntry::from_row,
            )
            .map_err(read)?;
        rows.map(|row| Ok(row.map_err(read)?.into_entry()?.event))
            .collect()
    }

    /// Returns cursor-ordered direct causal children.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when retained entries cannot be read.
    pub fn children(
        &self,
        event_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<Event>, DispatchError> {
        let filter = EventFilter {
            caused_by: Some(event_id.to_owned()),
            limit,
            ..EventFilter::default()
        };
        self.list_events(&filter)
    }

    /// Returns the oldest reachable causal ancestor through one event.
    ///
    /// Missing parents and repeated ids terminate traversal because they are
    /// valid application metadata, not journal-chain corruption.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a retained entry cannot be read.
    pub fn causal_chain(&self, event_id: &str) -> Result<Vec<Event>, DispatchError> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut current = self.get_event(event_id)?;
        while let Some(event) = current {
            if !seen.insert(event.id.clone()) {
                break;
            }
            let caused_by = event.caused_by.clone();
            chain.push(event);
            let Some(caused_by) = caused_by else {
                break;
            };
            current = self.get_event(&caused_by)?;
        }
        chain.reverse();
        Ok(chain)
    }

    /// Returns the oldest reachable causal root event for `event_id`, or `None`
    /// when `event_id` does not exist in the journal.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a retained entry cannot be read.
    pub fn causal_root(&self, event_id: &str) -> Result<Option<Event>, DispatchError> {
        Ok(self.causal_chain(event_id)?.into_iter().next())
    }

    /// Returns every reachable causal descendant of `event_id` in cursor order.
    ///
    /// Traversal is cycle-safe; `event_id` itself is not included in the result.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when retained entries cannot be read.
    pub fn causal_descendants(
        &self,
        event_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<Event>, DispatchError> {
        if self.get_event(event_id)?.is_none() {
            return Ok(Vec::new());
        }
        let mut visited = HashSet::new();
        visited.insert(event_id.to_owned());
        let mut frontier = std::collections::VecDeque::new();
        frontier.push_back(event_id.to_owned());
        let mut descendants = Vec::new();
        while let Some(parent_id) = frontier.pop_front() {
            for child in self.children(&parent_id, None)? {
                if visited.insert(child.id.clone()) {
                    frontier.push_back(child.id.clone());
                    descendants.push(child);
                }
            }
        }
        descendants.sort_by_key(|event| event.cursor.unwrap_or(u64::MAX));
        if let Some(limit) = limit {
            descendants.truncate(limit);
        }
        Ok(descendants)
    }

    /// Reconstructs and verifies every retained journal-v0 proof value.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] for unreadable stored proof fields or the
    /// first semantic divergence reported by `ansi-journal`.
    pub fn verify_journal(
        &self,
        expectation: HeadExpectation<'_>,
    ) -> Result<VerificationReport, DispatchError> {
        let entries = load_entries(&self.connection, false)?;
        verify(&entries, expectation).map_err(DispatchError::Verification)
    }
}

/// Returns a retained event id that `event_id` extends by `_`, or that
/// extends `event_id` by `_`.
fn overlapping_event_id(
    connection: &Connection,
    event_id: &str,
) -> Result<Option<String>, DispatchError> {
    for (index, _separator) in event_id.match_indices('_') {
        let prefix = &event_id[..index];
        if !prefix.is_empty() && entry_by_field(connection, "event_id", prefix)?.is_some() {
            return Ok(Some(prefix.to_owned()));
        }
    }
    // Every id starting with `event_id_` sorts between it and `event_id``,
    // the character after `_`.
    connection
        .query_row(
            "SELECT event_id FROM journal_entries
             WHERE event_id > ?1 AND event_id < ?2
             ORDER BY event_id LIMIT 1",
            params![format!("{event_id}_"), format!("{event_id}`")],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| database_error("read overlapping event id", error))
}

pub(super) fn same_logical_event(candidate: &Event, retained: &Event) -> bool {
    let mut retained = retained.clone();
    retained.cursor = candidate.cursor;
    candidate == &retained
}

pub(super) fn same_lifecycle_intention(candidate: &Event, retained: &Event) -> bool {
    candidate.event_type == retained.event_type
        && candidate.source == retained.source
        && candidate.payload == retained.payload
        && candidate.idempotency_key == retained.idempotency_key
        && candidate.caused_by == retained.caused_by
        && candidate.session_id == retained.session_id
        && candidate.run_id == retained.run_id
        && candidate.turn_id == retained.turn_id
}

/// Appends a runtime lifecycle candidate, classifying divergent id
/// duplicates as identity collisions.
///
/// Every lifecycle path already treated a payload difference under a reused
/// id as a collision, so the journal-level mismatch keeps that shape instead
/// of surfacing as a bare append failure.
pub(super) fn append_lifecycle_candidate(
    transaction: &Transaction<'_>,
    event: Event,
) -> Result<AppendOutcome, DispatchError> {
    let event_id = event.id.clone();
    match append_in_transaction(transaction, event) {
        Ok(outcome) => Ok(outcome),
        Err(DispatchError::Append(AppendError::DuplicateIdPayloadMismatch)) => {
            Err(DispatchError::RuntimeEventIdentityCollision { event_id })
        }
        Err(error) => Err(error),
    }
}

pub(super) fn append_runtime_event(
    transaction: &Transaction<'_>,
    event: Event,
) -> Result<AppendOutcome, DispatchError> {
    validate_event_identity(&event)?;
    let candidate = event.clone();
    let outcome = append_lifecycle_candidate(transaction, event)?;
    if !outcome.inserted && !same_lifecycle_intention(&candidate, &outcome.event) {
        return Err(DispatchError::RuntimeEventIdentityCollision {
            event_id: candidate.id,
        });
    }
    if outcome.inserted {
        index_event(transaction, &outcome.event)?;
    }
    Ok(outcome)
}

pub(super) fn validate_distinct_runtime_identities(
    identities: &[RuntimeEventIdentity],
) -> Result<(), DispatchError> {
    let mut seen = HashSet::new();
    for identity in identities {
        if !seen.insert(identity.id()) {
            return Err(DispatchError::DuplicateRuntimeEventIdentity {
                event_id: identity.id().to_owned(),
            });
        }
    }
    Ok(())
}

pub(super) fn validate_event_identity(event: &Event) -> Result<(), DispatchError> {
    if event.id.is_empty() {
        return Err(AppendError::EmptyId.into());
    }
    if event.event_type.is_empty() {
        return Err(AppendError::EmptyEventType.into());
    }
    if event.source.is_empty() {
        return Err(AppendError::EmptySource.into());
    }
    Ok(())
}

pub(super) fn append_in_transaction(
    transaction: &Transaction<'_>,
    event: Event,
) -> Result<AppendOutcome, DispatchError> {
    if let Some(entry) = entry_by_field(transaction, "event_id", &event.id)? {
        let payload = canonical_payload(&event.payload).map_err(AppendError::PayloadEncoding)?;
        if payload_address(&payload) != entry.payload_address {
            return Err(AppendError::DuplicateIdPayloadMismatch.into());
        }
        return Ok(AppendOutcome {
            event: entry.event,
            inserted: false,
        });
    }
    if let Some(idempotency_key) = &event.idempotency_key
        && let Some(entry) = entry_by_field(transaction, "idempotency_key", idempotency_key)?
    {
        return Ok(AppendOutcome {
            event: entry.event,
            inserted: false,
        });
    }

    let anchor = last_entry_anchor(transaction)?;
    let (cursor, previous_address) = match anchor {
        Some((cursor, address)) => {
            let Some(cursor) = cursor.checked_add(1) else {
                return Err(AppendError::CursorExhausted.into());
            };
            (cursor, Some(address))
        }
        None => (1, None),
    };
    if cursor > i64::MAX as u64 {
        return Err(AppendError::CursorExhausted.into());
    }
    let entry = JournalEntry::new(event, cursor, previous_address)?;
    let previous_address = entry
        .previous_address
        .map(|address| address.as_bytes().to_vec());
    transaction
        .execute(
            "INSERT INTO journal_entries (
                cursor, event_id, event_type, source, payload_bytes,
                payload_address, idempotency_key, caused_by, session_id,
                run_id, turn_id, timestamp_ms, previous_address, entry_address
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
             )",
            params![
                cursor as i64,
                &entry.event.id,
                &entry.event.event_type,
                &entry.event.source,
                &entry.payload_bytes,
                entry.payload_address.as_bytes().as_slice(),
                entry.event.idempotency_key.as_deref(),
                entry.event.caused_by.as_deref(),
                entry.event.session_id.as_deref(),
                entry.event.run_id.as_deref(),
                entry.event.turn_id.as_deref(),
                entry.event.timestamp_ms,
                previous_address,
                entry.entry_address.as_bytes().as_slice(),
            ],
        )
        .map_err(|error| database_error("insert journal entry", error))?;
    Ok(AppendOutcome {
        event: entry.event,
        inserted: true,
    })
}

pub(super) fn entry_by_field(
    connection: &Connection,
    field: &'static str,
    value: &str,
) -> Result<Option<JournalEntry>, DispatchError> {
    let sql = if field == "event_id" {
        format!("SELECT {ENTRY_COLUMNS} FROM journal_entries WHERE event_id = ?1")
    } else if field == "idempotency_key" {
        format!("SELECT {ENTRY_COLUMNS} FROM journal_entries WHERE idempotency_key = ?1")
    } else {
        return Err(DispatchError::Database {
            operation: "select journal entry",
            source: format!("unsupported lookup field {field:?}").into(),
        });
    };
    let stored = connection
        .query_row(&sql, params![value], StoredEntry::from_row)
        .optional()
        .map_err(|error| database_error("select journal entry", error))?;
    stored.map(StoredEntry::into_entry).transpose()
}

/// The position of the newest journal entry, or zero for an empty journal.
pub(super) fn journal_head_cursor(connection: &Connection) -> Result<u64, DispatchError> {
    let head: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(cursor), 0) FROM journal_entries",
            [],
            |row| row.get(0),
        )
        .map_err(|database| database_error("read journal head", database))?;
    u64::try_from(head).map_err(|_error| DispatchError::CorruptJournal {
        cursor: None,
        field: "cursor",
    })
}

fn last_entry_anchor(connection: &Connection) -> Result<Option<(u64, Hash)>, DispatchError> {
    let stored = connection
        .query_row(
            "SELECT cursor, entry_address
             FROM journal_entries ORDER BY cursor DESC LIMIT 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
        )
        .optional()
        .map_err(|error| database_error("read journal head", error))?;
    let Some((cursor, address)) = stored else {
        return Ok(None);
    };
    let cursor = decode_cursor(cursor)?;
    let address = decode_hash(Some(cursor), "entry_address", address)?;
    Ok(Some((cursor, address)))
}

pub(super) fn load_entries(
    connection: &Connection,
    newest_first: bool,
) -> Result<Vec<JournalEntry>, DispatchError> {
    let order = if newest_first { "DESC" } else { "ASC" };
    let sql = format!("SELECT {ENTRY_COLUMNS} FROM journal_entries ORDER BY cursor {order}");
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| database_error("prepare journal read", error))?;
    let rows = statement
        .query_map([], StoredEntry::from_row)
        .map_err(|error| database_error("read journal entries", error))?;
    let mut entries = Vec::new();
    for row in rows {
        let stored = row.map_err(|error| database_error("read journal entry", error))?;
        entries.push(stored.into_entry()?);
    }
    Ok(entries)
}

/// Reads the entries a filter can select, applying exact-match fields, UTF-8
/// literal prefix bounds, cursor bounds, and `LIMIT` in SQL so a filtered read
/// never parses the whole journal. [`event_matches`] still double-checks every
/// returned row in Rust.
pub(super) fn load_entries_matching(
    connection: &Connection,
    filter: &EventFilter,
) -> Result<Vec<JournalEntry>, DispatchError> {
    let mut clauses = Vec::new();
    let mut values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    let exact = [
        ("event_type", &filter.event_type),
        ("session_id", &filter.session_id),
        ("run_id", &filter.run_id),
        ("turn_id", &filter.turn_id),
        ("caused_by", &filter.caused_by),
    ];
    for (column, value) in exact {
        let Some(value) = value else {
            continue;
        };
        values.push(Box::new(value.clone()));
        clauses.push(format!("{column} = ?{}", values.len()));
    }
    if let Some(prefix) = &filter.event_type_prefix
        && !prefix.is_empty()
    {
        values.push(Box::new(prefix.clone()));
        clauses.push(format!("event_type >= ?{}", values.len()));
        if let Some(upper) = utf8_prefix_upper_bound(prefix) {
            values.push(Box::new(upper));
            clauses.push(format!("event_type < ?{}", values.len()));
        }
    }
    if let Some(after_cursor) = filter.after_cursor {
        values.push(Box::new(i64::try_from(after_cursor).unwrap_or(i64::MAX)));
        clauses.push(format!("cursor > ?{}", values.len()));
    }
    if let Some(before_cursor) = filter.before_cursor
        && let Ok(cursor) = i64::try_from(before_cursor)
    {
        values.push(Box::new(cursor));
        clauses.push(format!("cursor < ?{}", values.len()));
    }
    let selection = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let order = if filter.newest_first { "DESC" } else { "ASC" };
    let limit = match filter.limit {
        Some(limit) => format!(" LIMIT {limit}"),
        None => String::new(),
    };
    let sql = format!(
        "SELECT {ENTRY_COLUMNS} FROM journal_entries{selection} ORDER BY cursor {order}{limit}"
    );
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| database_error("prepare journal read", error))?;
    let rows = statement
        .query_map(
            rusqlite::params_from_iter(values.iter().map(|value| value.as_ref())),
            StoredEntry::from_row,
        )
        .map_err(|error| database_error("read journal entries", error))?;
    let mut entries = Vec::new();
    for row in rows {
        let stored = row.map_err(|error| database_error("read journal entry", error))?;
        entries.push(stored.into_entry()?);
    }
    Ok(entries)
}

/// Returns the smallest valid UTF-8 string strictly greater than every string
/// starting with `prefix`, or `None` when no such string exists.
fn utf8_prefix_upper_bound(prefix: &str) -> Option<String> {
    for (index, ch) in prefix.char_indices().rev() {
        let mut next = u32::from(ch).checked_add(1)?;
        while next <= u32::from(char::MAX) {
            if let Some(next_char) = char::from_u32(next) {
                let mut upper = String::with_capacity(index + next_char.len_utf8());
                upper.push_str(&prefix[..index]);
                upper.push(next_char);
                return Some(upper);
            }
            next += 1;
        }
    }
    None
}

fn event_matches(event: &Event, filter: &EventFilter) -> bool {
    if let Some(expected) = &filter.event_type
        && &event.event_type != expected
    {
        return false;
    }
    if let Some(prefix) = &filter.event_type_prefix
        && !event.event_type.starts_with(prefix)
    {
        return false;
    }
    if let Some(expected) = &filter.session_id
        && event.session_id.as_ref() != Some(expected)
    {
        return false;
    }
    if let Some(expected) = &filter.run_id
        && event.run_id.as_ref() != Some(expected)
    {
        return false;
    }
    if let Some(expected) = &filter.turn_id
        && event.turn_id.as_ref() != Some(expected)
    {
        return false;
    }
    if let Some(expected) = &filter.caused_by
        && event.caused_by.as_ref() != Some(expected)
    {
        return false;
    }
    if let Some(after_cursor) = filter.after_cursor {
        let Some(cursor) = event.cursor else {
            return false;
        };
        if cursor <= after_cursor {
            return false;
        }
    }
    if let Some(before_cursor) = filter.before_cursor {
        let Some(cursor) = event.cursor else {
            return false;
        };
        if cursor >= before_cursor {
            return false;
        }
    }
    true
}

struct StoredEntry {
    cursor: i64,
    event_id: String,
    event_type: String,
    source: String,
    payload_bytes: Vec<u8>,
    payload_address: Vec<u8>,
    idempotency_key: Option<String>,
    caused_by: Option<String>,
    session_id: Option<String>,
    run_id: Option<String>,
    turn_id: Option<String>,
    timestamp_ms: i64,
    previous_address: Option<Vec<u8>>,
    entry_address: Vec<u8>,
}

impl StoredEntry {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(StoredEntry {
            cursor: row.get(0)?,
            event_id: row.get(1)?,
            event_type: row.get(2)?,
            source: row.get(3)?,
            payload_bytes: row.get(4)?,
            payload_address: row.get(5)?,
            idempotency_key: row.get(6)?,
            caused_by: row.get(7)?,
            session_id: row.get(8)?,
            run_id: row.get(9)?,
            turn_id: row.get(10)?,
            timestamp_ms: row.get(11)?,
            previous_address: row.get(12)?,
            entry_address: row.get(13)?,
        })
    }

    fn into_entry(self) -> Result<JournalEntry, DispatchError> {
        let cursor = decode_cursor(self.cursor)?;
        let payload: Map<String, Value> =
            serde_json::from_slice(&self.payload_bytes).map_err(|_error| {
                DispatchError::CorruptJournal {
                    cursor: Some(cursor),
                    field: "payload_bytes",
                }
            })?;
        let payload_address = decode_hash(Some(cursor), "payload_address", self.payload_address)?;
        let previous_address = self
            .previous_address
            .map(|address| decode_hash(Some(cursor), "previous_address", address))
            .transpose()?;
        let entry_address = decode_hash(Some(cursor), "entry_address", self.entry_address)?;
        Ok(JournalEntry {
            event: Event {
                id: self.event_id,
                event_type: self.event_type,
                source: self.source,
                payload,
                idempotency_key: self.idempotency_key,
                caused_by: self.caused_by,
                session_id: self.session_id,
                run_id: self.run_id,
                turn_id: self.turn_id,
                timestamp_ms: self.timestamp_ms,
                cursor: Some(cursor),
            },
            payload_bytes: self.payload_bytes,
            payload_address,
            previous_address,
            entry_address,
        })
    }
}

pub(super) fn decode_cursor(cursor: i64) -> Result<u64, DispatchError> {
    if cursor <= 0 {
        return Err(DispatchError::CorruptJournal {
            cursor: None,
            field: "cursor",
        });
    }
    Ok(cursor as u64)
}

fn decode_hash(
    cursor: Option<u64>,
    field: &'static str,
    bytes: Vec<u8>,
) -> Result<Hash, DispatchError> {
    let bytes: Result<[u8; 32], Vec<u8>> = bytes.try_into();
    let Ok(bytes) = bytes else {
        return Err(DispatchError::CorruptJournal { cursor, field });
    };
    Ok(Hash::from_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::utf8_prefix_upper_bound;

    #[test]
    fn prefix_upper_bound_matches_utf8_byte_order() {
        assert_eq!(
            utf8_prefix_upper_bound("ansi.job.").as_deref(),
            Some("ansi.job/")
        );
        assert_eq!(utf8_prefix_upper_bound("a%_").as_deref(), Some("a%`"));
        assert_eq!(utf8_prefix_upper_bound("\u{7f}").as_deref(), Some("\u{80}"));
        assert_eq!(
            utf8_prefix_upper_bound("\u{d7ff}").as_deref(),
            Some("\u{e000}")
        );
        assert_eq!(utf8_prefix_upper_bound("a\u{10ffff}").as_deref(), Some("b"));
        assert_eq!(utf8_prefix_upper_bound("\u{10ffff}"), None);
    }
}
