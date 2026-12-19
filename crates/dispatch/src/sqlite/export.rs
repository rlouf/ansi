//! Lossless, chain-verified `journal-v0` JSONL export and import.
//!
//! Export reads `journal_entries` in strict ascending cursor order and verifies
//! every content address and chain link before writing versioned JSONL lines.
//! Import refuses non-empty stores, verifies every record's contiguous cursor,
//! canonical payload hash, predecessor link, and chain address inside a single
//! immediate transaction, inserts the rows, and rebuilds all SQLite projections
//! before committing.

use std::collections::HashSet;
use std::io::{BufRead, Write};

use ansi_journal::{
    AppendError, Event, JournalEntry, VerificationError, VerificationErrorKind, canonical_payload,
    entry_address, payload_address,
};
use ansi_substrate::Hash;
use rusqlite::{TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::journal::load_entries;
use super::projection::rebuild_projections_in_transaction;
use super::release::check_journal_level;
use super::schema::PROJECTION_EPOCH;
use super::{Dispatch, DispatchError, database_error};

/// Format tag carried by every `journal-v0` JSONL export record.
pub const JOURNAL_EXPORT_FORMAT: &str = "journal-v0";

/// One versioned, chain-verifiable `journal-v0` JSONL record.
///
/// Each line emitted by [`Dispatch::export_journal`] and consumed by
/// [`Dispatch::import_journal`] serializes one [`JournalExportRecord`].
/// Canonical payload bytes are reconstructed on import via
/// `ansi_journal::canonical_payload` (which delegates to
/// `ansi_substrate::canonical_json`) and verified against `payload_address`
/// and `entry_address`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalExportRecord {
    /// Version tag identifying the export format (`"journal-v0"`).
    pub format: String,
    /// Monotonic 1-based journal cursor.
    pub cursor: u64,
    /// Opaque durable event identifier.
    pub event_id: String,
    /// Event vocabulary type name.
    pub event_type: String,
    /// Event producer source identifier.
    pub source: String,
    /// Event-specific JSON object payload.
    pub payload: Map<String, Value>,
    /// BLAKE3 content address of the canonical payload bytes (`b3:...`).
    pub payload_address: Hash,
    /// Optional global idempotency key.
    pub idempotency_key: Option<String>,
    /// Optional causal parent event identifier.
    pub caused_by: Option<String>,
    /// Optional session association.
    pub session_id: Option<String>,
    /// Optional run association.
    pub run_id: Option<String>,
    /// Optional turn association.
    pub turn_id: Option<String>,
    /// Producer timestamp in Unix milliseconds.
    pub timestamp_ms: i64,
    /// Chain address of the preceding journal entry, or `None` for cursor 1.
    pub previous_address: Option<Hash>,
    /// Chain-domain address of this journal entry (`b3:...`).
    pub entry_address: Hash,
}

impl JournalExportRecord {
    fn from_entry(entry: JournalEntry) -> Result<Self, DispatchError> {
        let cursor = entry.event.cursor.ok_or(DispatchError::CorruptJournal {
            cursor: None,
            field: "cursor",
        })?;
        Ok(Self {
            format: JOURNAL_EXPORT_FORMAT.to_owned(),
            cursor,
            event_id: entry.event.id,
            event_type: entry.event.event_type,
            source: entry.event.source,
            payload: entry.event.payload,
            payload_address: entry.payload_address,
            idempotency_key: entry.event.idempotency_key,
            caused_by: entry.event.caused_by,
            session_id: entry.event.session_id,
            run_id: entry.event.run_id,
            turn_id: entry.event.turn_id,
            timestamp_ms: entry.event.timestamp_ms,
            previous_address: entry.previous_address,
            entry_address: entry.entry_address,
        })
    }
}

/// Verifies the journal a connection reads and writes it as JSON lines.
fn export_entries(
    connection: &rusqlite::Connection,
    writer: &mut impl Write,
) -> Result<usize, DispatchError> {
    let entries = load_entries(connection, false)?;
    let mut verifier = ChainVerifier::new();
    for entry in &entries {
        verifier.verify_next(entry)?;
    }
    let count = entries.len();
    for entry in entries {
        let record = JournalExportRecord::from_entry(entry)?;
        let line = serde_json::to_string(&record).map_err(|error| DispatchError::Transport {
            detail: format!("failed to encode journal export record: {error}"),
        })?;
        writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .map_err(|error| DispatchError::Transport {
                detail: format!("failed to write journal export: {error}"),
            })?;
    }
    writer.flush().map_err(|error| DispatchError::Transport {
        detail: format!("failed to flush journal export: {error}"),
    })?;
    Ok(count)
}

impl Dispatch {
    /// Exports the verified `journal-v0` hash chain as newline-delimited JSON.
    ///
    /// Reads every row in `journal_entries` in `ORDER BY cursor ASC`, verifies
    /// contiguous `1..=n` cursors, unique ids and idempotency keys, canonical
    /// payload bytes and `payload_address`, `previous_address` linkage, and
    /// `entry_address` chain hashes before emitting `\n`-terminated JSON lines.
    /// Returns the number of exported entries.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError::Verification`] or [`DispatchError::CorruptJournal`]
    /// if the retained journal fails chain verification, [`DispatchError::Transport`]
    /// if writing to `writer` fails, or [`DispatchError::Database`] on storage
    /// errors.
    pub fn export_journal(&self, writer: &mut impl Write) -> Result<usize, DispatchError> {
        export_entries(&self.connection, writer)
    }

    /// Exports the verified journal of the store at `path` without opening
    /// the store for use.
    ///
    /// Reads through a read-only connection and applies none of the checks
    /// of an open, so a release can save the journal of a store before it
    /// rebuilds a projection or writes an entry. The lines are those of
    /// [`Dispatch::export_journal`]. Returns the number of exported entries,
    /// which is also the cursor of the last one.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the file is missing or cannot be read,
    /// when the journal fails chain verification, or when `writer` fails.
    pub fn export_journal_from(
        path: impl AsRef<std::path::Path>,
        writer: &mut impl Write,
    ) -> Result<usize, DispatchError> {
        let connection =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|error| database_error("open for export", error))?;
        connection
            .busy_timeout(super::BUSY_TIMEOUT)
            .map_err(|error| database_error("configure export timeout", error))?;
        export_entries(&connection, writer)
    }

    /// Imports a verified `journal-v0` JSONL stream into an empty database and
    /// rebuilds all SQLite projections atomically.
    ///
    /// Runs inside a single immediate transaction. Refuses if `journal_entries`
    /// already contains any rows. Every non-empty line is parsed, verified for
    /// format `"journal-v0"`, contiguous cursor `1..=n`, canonical payload
    /// address, predecessor linkage, and `entry_address` chain hash, inserted
    /// into `journal_entries`, and replayed into projections before commit. Any
    /// failure rolls back the entire transaction so the target store remains
    /// untouched.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError::Transport`] when the target database is
    /// non-empty, when reading fails, or when a JSONL record is malformed or
    /// carries an unsupported format; [`DispatchError::Verification`] when
    /// cursor order, uniqueness, payload address, predecessor link, or entry
    /// address fails verification; [`DispatchError::JournalLevel`] when a
    /// release above this one wrote the journal; or another [`DispatchError`]
    /// when insertion or projection rebuild fails.
    pub fn import_journal(&mut self, reader: &mut impl BufRead) -> Result<usize, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| database_error("begin journal import", error))?;
        let existing: i64 = transaction
            .query_row("SELECT COUNT(*) FROM journal_entries", [], |row| row.get(0))
            .map_err(|error| database_error("check target journal", error))?;
        if existing > 0 {
            return Err(DispatchError::Transport {
                detail: format!(
                    "cannot import into a non-empty journal ({existing} existing entries)"
                ),
            });
        }

        let mut verifier = ChainVerifier::new();
        let mut line = String::new();
        let mut line_number: usize = 0;

        loop {
            line.clear();
            let read = reader
                .read_line(&mut line)
                .map_err(|error| DispatchError::Transport {
                    detail: format!("failed to read journal import: {error}"),
                })?;
            if read == 0 {
                break;
            }
            line_number += 1;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let record: JournalExportRecord =
                serde_json::from_str(trimmed).map_err(|error| DispatchError::Transport {
                    detail: format!("invalid journal import record at line {line_number}: {error}"),
                })?;
            if record.format != JOURNAL_EXPORT_FORMAT {
                return Err(DispatchError::Transport {
                    detail: format!(
                        "unsupported journal export format {:?} at line {line_number}; expected {:?}",
                        record.format, JOURNAL_EXPORT_FORMAT
                    ),
                });
            }

            let payload_bytes = canonical_payload(&record.payload).map_err(|_error| {
                DispatchError::Verification(VerificationError {
                    entries_checked: verifier.entries_checked,
                    event_id: Some(record.event_id.clone()),
                    cursor: Some(record.cursor),
                    kind: VerificationErrorKind::PayloadEncoding,
                })
            })?;
            let entry = JournalEntry {
                event: Event {
                    id: record.event_id,
                    event_type: record.event_type,
                    source: record.source,
                    payload: record.payload,
                    idempotency_key: record.idempotency_key,
                    caused_by: record.caused_by,
                    session_id: record.session_id,
                    run_id: record.run_id,
                    turn_id: record.turn_id,
                    timestamp_ms: record.timestamp_ms,
                    cursor: Some(record.cursor),
                },
                payload_bytes,
                payload_address: record.payload_address,
                previous_address: record.previous_address,
                entry_address: record.entry_address,
            };

            let cursor_i64 = verifier.verify_next(&entry)?;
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
                        cursor_i64,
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
                .map_err(|error| database_error("insert imported journal entry", error))?;
        }

        // Refuse the journal of a release above this one before replay reads
        // it. The transaction rolls back and the target stays empty.
        check_journal_level(&transaction)?;
        let replayed = rebuild_projections_in_transaction(&transaction)?;
        transaction
            .execute(
                "UPDATE dispatch_schema SET projection_epoch = ?1 WHERE singleton = 1",
                params![PROJECTION_EPOCH],
            )
            .map_err(|error| database_error("record projection epoch", error))?;
        transaction
            .commit()
            .map_err(|error| database_error("commit journal import", error))?;
        Ok(replayed)
    }
}

struct ChainVerifier {
    entries_checked: usize,
    previous_cursor: Option<u64>,
    previous_address: Option<Hash>,
    seen_ids: HashSet<String>,
    seen_idempotency_keys: HashSet<String>,
}

impl ChainVerifier {
    fn new() -> Self {
        Self {
            entries_checked: 0,
            previous_cursor: None,
            previous_address: None,
            seen_ids: HashSet::new(),
            seen_idempotency_keys: HashSet::new(),
        }
    }

    fn verify_next(&mut self, entry: &JournalEntry) -> Result<i64, DispatchError> {
        let expected_cursor = u64::try_from(self.entries_checked)
            .ok()
            .and_then(|count| count.checked_add(1))
            .ok_or(AppendError::CursorExhausted)?;
        let actual_cursor = entry.event.cursor;
        if actual_cursor != Some(expected_cursor) {
            return Err(self.error(
                &entry.event.id,
                actual_cursor,
                VerificationErrorKind::CursorOrder {
                    previous: self.previous_cursor,
                    actual: actual_cursor,
                },
            ));
        }
        let cursor_i64 = i64::try_from(expected_cursor)
            .map_err(|_error| DispatchError::Append(AppendError::CursorExhausted))?;
        if !self.seen_ids.insert(entry.event.id.clone()) {
            return Err(self.error(
                &entry.event.id,
                actual_cursor,
                VerificationErrorKind::DuplicateId,
            ));
        }
        if let Some(idempotency_key) = &entry.event.idempotency_key
            && !self.seen_idempotency_keys.insert(idempotency_key.clone())
        {
            return Err(self.error(
                &entry.event.id,
                actual_cursor,
                VerificationErrorKind::DuplicateIdempotencyKey {
                    key: idempotency_key.clone(),
                },
            ));
        }
        let Ok(canonical) = canonical_payload(&entry.event.payload) else {
            return Err(self.error(
                &entry.event.id,
                actual_cursor,
                VerificationErrorKind::PayloadEncoding,
            ));
        };
        if entry.payload_bytes != canonical {
            return Err(self.error(
                &entry.event.id,
                actual_cursor,
                VerificationErrorKind::PayloadEncoding,
            ));
        }
        let expected_payload_address = payload_address(&canonical);
        if entry.payload_address != expected_payload_address {
            return Err(self.error(
                &entry.event.id,
                actual_cursor,
                VerificationErrorKind::PayloadAddressMismatch {
                    expected: expected_payload_address,
                    actual: entry.payload_address,
                },
            ));
        }
        if entry.previous_address != self.previous_address {
            return Err(self.error(
                &entry.event.id,
                actual_cursor,
                VerificationErrorKind::PreviousAddressMismatch {
                    expected: self.previous_address,
                    actual: entry.previous_address,
                },
            ));
        }
        let expected_entry_address = entry_address(
            &entry.event,
            &expected_payload_address,
            self.previous_address.as_ref(),
        )
        .ok();
        if expected_entry_address != Some(entry.entry_address) {
            return Err(self.error(
                &entry.event.id,
                actual_cursor,
                VerificationErrorKind::EntryAddressMismatch {
                    expected: expected_entry_address,
                    actual: entry.entry_address,
                },
            ));
        }

        self.entries_checked += 1;
        self.previous_cursor = Some(expected_cursor);
        self.previous_address = Some(entry.entry_address);
        Ok(cursor_i64)
    }

    fn error(
        &self,
        event_id: &str,
        cursor: Option<u64>,
        kind: VerificationErrorKind,
    ) -> DispatchError {
        DispatchError::Verification(VerificationError {
            entries_checked: self.entries_checked,
            event_id: Some(event_id.to_owned()),
            cursor,
            kind,
        })
    }
}
