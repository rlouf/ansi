//! Creates and checks the SQLite schema a Dispatch store opens with.
//!
//! Every open passes through here, so a store with an unknown base epoch or
//! a journal level above this release is refused, and one whose projections
//! have another layout is rebuilt before any read sees its tables.

use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::projection::rebuild_projections_in_transaction;
use super::release::check_journal_level;
use super::{Dispatch, DispatchError, database_error};

/// The layout of the durable base tables. There is no migration path: a
/// database from another base epoch is refused, never rewritten.
pub(super) const BASE_EPOCH: i64 = 2;
/// The layout of the projection tables. They hold nothing the journal does
/// not, so a store with any other projection epoch, older or newer, is
/// dropped and rebuilt from the journal once its journal level is readable.
pub(super) const PROJECTION_EPOCH: i64 = 17;
pub(super) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) const CREATE_SCHEMA: &str = "
    CREATE TABLE dispatch_schema (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        base_epoch INTEGER NOT NULL CHECK (base_epoch > 0),
        projection_epoch INTEGER NOT NULL CHECK (projection_epoch >= 0)
    ) STRICT;

    CREATE TABLE journal_entries (
        cursor INTEGER PRIMARY KEY CHECK (cursor > 0),
        event_id TEXT NOT NULL UNIQUE CHECK (length(event_id) > 0),
        event_type TEXT NOT NULL CHECK (length(event_type) > 0),
        source TEXT NOT NULL CHECK (length(source) > 0),
        payload_bytes BLOB NOT NULL,
        payload_address BLOB NOT NULL CHECK (length(payload_address) = 32),
        idempotency_key TEXT,
        caused_by TEXT,
        session_id TEXT,
        run_id TEXT,
        turn_id TEXT,
        timestamp_ms INTEGER NOT NULL,
        previous_address BLOB CHECK (
            previous_address IS NULL OR length(previous_address) = 32
        ),
        entry_address BLOB NOT NULL CHECK (length(entry_address) = 32)
    ) STRICT;

    CREATE UNIQUE INDEX journal_entries_idempotency
        ON journal_entries(idempotency_key)
        WHERE idempotency_key IS NOT NULL;
    CREATE INDEX journal_entries_event_type
        ON journal_entries(event_type, cursor);
    CREATE INDEX journal_entries_session
        ON journal_entries(session_id, cursor);
    CREATE INDEX journal_entries_run
        ON journal_entries(run_id, cursor);
    CREATE INDEX journal_entries_turn
        ON journal_entries(turn_id, cursor);
    CREATE INDEX journal_entries_parent
        ON journal_entries(caused_by, cursor);
";

pub(super) const CREATE_PROJECTIONS: &str = "
    CREATE TABLE queue_items (
        queue_item_id TEXT PRIMARY KEY CHECK (length(queue_item_id) > 0),
        event_id TEXT NOT NULL CHECK (length(event_id) > 0),
        target_agent TEXT NOT NULL,
        project_revision TEXT,
        session_id TEXT,
        lock_keys_json TEXT NOT NULL DEFAULT '[]',
        input_cursor INTEGER NOT NULL CHECK (input_cursor > 0),
        status TEXT NOT NULL CHECK (status IN (
            'pending', 'available', 'claimed', 'completed', 'failed',
            'cancelled', 'retry_scheduled', 'dead_lettered', 'unhandled'
        )),
        available_at INTEGER,
        cancel_requested_event_id TEXT,
        cancel_requested_at INTEGER,
        cancel_reason TEXT,
        attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
        last_error TEXT,
        updated_at INTEGER NOT NULL,
        UNIQUE (event_id, target_agent),
        FOREIGN KEY (event_id) REFERENCES journal_entries(event_id)
    ) STRICT;
    CREATE INDEX queue_items_session_order
        ON queue_items(session_id, input_cursor, status);
    CREATE INDEX queue_items_unbound_order
        ON queue_items(target_agent, input_cursor, status);
    CREATE INDEX queue_items_claim_order
        ON queue_items(status, available_at, input_cursor, queue_item_id);
    CREATE TABLE queue_claims (
        queue_item_id TEXT PRIMARY KEY CHECK (length(queue_item_id) > 0),
        worker_name TEXT NOT NULL CHECK (length(worker_name) > 0),
        claim_token TEXT NOT NULL UNIQUE CHECK (length(claim_token) > 0),
        claimed_at INTEGER NOT NULL,
        claimed_until INTEGER NOT NULL,
        CHECK (claimed_until > claimed_at),
        FOREIGN KEY (queue_item_id) REFERENCES queue_items(queue_item_id)
            ON DELETE CASCADE
    ) STRICT;
    CREATE TABLE attempts (
        attempt_id TEXT PRIMARY KEY CHECK (length(attempt_id) > 0),
        queue_item_id TEXT NOT NULL CHECK (length(queue_item_id) > 0),
        event_id TEXT NOT NULL CHECK (length(event_id) > 0),
        attempt_number INTEGER NOT NULL CHECK (attempt_number > 0),
        target_agent TEXT NOT NULL CHECK (length(target_agent) > 0),
        worker_name TEXT,
        claim_token TEXT,
        status TEXT NOT NULL CHECK (status IN (
            'running', 'completed', 'failed', 'cancelled'
        )),
        started_at TEXT NOT NULL CHECK (length(started_at) > 0),
        heartbeat_at INTEGER,
        finished_at TEXT,
        error TEXT,
        session_id TEXT,
        run_id TEXT,
        project_revision TEXT,
        UNIQUE (queue_item_id, attempt_number),
        FOREIGN KEY (queue_item_id) REFERENCES queue_items(queue_item_id),
        FOREIGN KEY (event_id) REFERENCES journal_entries(event_id)
    ) STRICT;
    CREATE TABLE locks (
        lock_key TEXT PRIMARY KEY CHECK (length(lock_key) > 0),
        owner TEXT NOT NULL CHECK (length(owner) > 0),
        acquired_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL,
        CHECK (expires_at > acquired_at),
        FOREIGN KEY (owner) REFERENCES queue_claims(claim_token)
            ON DELETE CASCADE
    ) STRICT;
    CREATE TABLE waits (
        handle TEXT PRIMARY KEY CHECK (length(handle) > 0),
        agent_id TEXT NOT NULL CHECK (length(agent_id) > 0),
        session_id TEXT NOT NULL CHECK (length(session_id) > 0),
        event_type TEXT NOT NULL CHECK (length(event_type) > 0),
        fields_json TEXT NOT NULL,
        where_json TEXT NOT NULL,
        deadline_ms INTEGER,
        source_queue_item_id TEXT NOT NULL CHECK (length(source_queue_item_id) > 0),
        project_revision TEXT,
        created_event_id TEXT NOT NULL UNIQUE CHECK (length(created_event_id) > 0),
        status TEXT NOT NULL CHECK (status IN (
            'active', 'matched', 'timed_out', 'cancelled'
        )),
        matched_event_id TEXT,
        terminal_event_id TEXT,
        updated_at INTEGER NOT NULL,
        from_cursor INTEGER NOT NULL CHECK (from_cursor >= 0),
        created_cursor INTEGER NOT NULL CHECK (created_cursor >= from_cursor),
        arms_json TEXT NOT NULL,
        mode TEXT NOT NULL CHECK (mode IN ('any', 'all')),
        source_run_id TEXT,
        FOREIGN KEY (created_event_id) REFERENCES journal_entries(event_id),
        FOREIGN KEY (matched_event_id) REFERENCES journal_entries(event_id),
        FOREIGN KEY (terminal_event_id) REFERENCES journal_entries(event_id)
    ) STRICT;
    CREATE UNIQUE INDEX waits_one_active_per_session
        ON waits(session_id) WHERE status = 'active';
    CREATE INDEX waits_creation_order
        ON waits(status, created_cursor, handle);
    CREATE INDEX waits_deadline_order
        ON waits(status, deadline_ms, created_event_id, handle);
    CREATE TABLE watches (
        handle TEXT PRIMARY KEY CHECK (length(handle) > 0),
        agent_id TEXT NOT NULL CHECK (length(agent_id) > 0),
        session_id TEXT NOT NULL CHECK (length(session_id) > 0),
        event_type TEXT NOT NULL CHECK (length(event_type) > 0),
        fields_json TEXT NOT NULL,
        where_json TEXT NOT NULL,
        from_cursor INTEGER NOT NULL CHECK (from_cursor >= 0),
        created_cursor INTEGER NOT NULL CHECK (created_cursor >= 0),
        created_event_id TEXT NOT NULL UNIQUE CHECK (length(created_event_id) > 0),
        status TEXT NOT NULL CHECK (status IN ('active', 'removed')),
        source_run_id TEXT,
        removed_event_id TEXT,
        updated_at INTEGER NOT NULL,
        FOREIGN KEY (created_event_id) REFERENCES journal_entries(event_id),
        FOREIGN KEY (removed_event_id) REFERENCES journal_entries(event_id)
    ) STRICT;
    CREATE INDEX watches_of_session
        ON watches(session_id, status, created_cursor, handle);
    CREATE TABLE mail_consumed (
        session_id TEXT NOT NULL CHECK (length(session_id) > 0),
        event_id TEXT NOT NULL CHECK (length(event_id) > 0),
        cursor INTEGER NOT NULL CHECK (cursor >= 0),
        PRIMARY KEY (session_id, event_id)
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE deferred_publications (
        handle TEXT PRIMARY KEY CHECK (length(handle) > 0),
        event_type TEXT NOT NULL CHECK (length(event_type) > 0),
        payload_json TEXT NOT NULL,
        publish_at_ms INTEGER NOT NULL,
        source_agent_id TEXT NOT NULL CHECK (length(source_agent_id) > 0),
        source_session_id TEXT,
        source_run_id TEXT,
        source_queue_item_id TEXT NOT NULL CHECK (length(source_queue_item_id) > 0),
        position INTEGER NOT NULL CHECK (position >= 0),
        created_event_id TEXT NOT NULL UNIQUE CHECK (length(created_event_id) > 0),
        status TEXT NOT NULL CHECK (status IN (
            'pending', 'claimed', 'published', 'cancelled'
        )),
        published_event_id TEXT,
        terminal_event_id TEXT,
        updated_at INTEGER NOT NULL,
        FOREIGN KEY (created_event_id) REFERENCES journal_entries(event_id),
        FOREIGN KEY (published_event_id) REFERENCES journal_entries(event_id),
        FOREIGN KEY (terminal_event_id) REFERENCES journal_entries(event_id)
    ) STRICT;
    CREATE INDEX deferred_publications_due_order
        ON deferred_publications(status, publish_at_ms, created_event_id, handle);
    CREATE TABLE effects (
        effect_key TEXT PRIMARY KEY CHECK (length(effect_key) > 0),
        operation TEXT NOT NULL CHECK (length(operation) > 0),
        semantics TEXT NOT NULL CHECK (semantics IN (
            'idempotent_with_key', 'connector_deduplicated',
            'at_least_once', 'unsafe_to_retry'
        )),
        scope TEXT NOT NULL CHECK (length(scope) > 0),
        queue_item_id TEXT,
        params_json TEXT NOT NULL,
        status TEXT NOT NULL CHECK (status IN (
            'planned', 'started', 'completed', 'failed', 'ambiguous'
        )),
        result_json TEXT,
        caused_by TEXT NOT NULL CHECK (length(caused_by) > 0),
        planned_event_id TEXT NOT NULL UNIQUE CHECK (length(planned_event_id) > 0),
        terminal_event_id TEXT,
        updated_at INTEGER NOT NULL,
        delivery_attempts INTEGER NOT NULL DEFAULT 0 CHECK (delivery_attempts >= 0),
        available_at INTEGER,
        FOREIGN KEY (planned_event_id) REFERENCES journal_entries(event_id),
        FOREIGN KEY (terminal_event_id) REFERENCES journal_entries(event_id)
    ) STRICT;
    CREATE INDEX effects_retry_blocker
        ON effects(queue_item_id, semantics, status);
";

pub(super) const CREATE_TRACE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS substrate_objects (
        object_id TEXT PRIMARY KEY CHECK (length(object_id) > 0),
        object_json BLOB NOT NULL
    ) STRICT;
    CREATE TABLE IF NOT EXISTS substrate_derivations (
        derivation_id TEXT PRIMARY KEY CHECK (length(derivation_id) > 0),
        output_id TEXT NOT NULL CHECK (length(output_id) > 0),
        derivation_json BLOB NOT NULL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS substrate_derivations_output
        ON substrate_derivations(output_id, derivation_id);
    CREATE TABLE IF NOT EXISTS consumer_cursors (
        consumer_name TEXT PRIMARY KEY CHECK (length(consumer_name) > 0),
        cursor INTEGER NOT NULL CHECK (cursor >= 0),
        updated_at INTEGER NOT NULL
    ) STRICT;
";

pub(super) const DROP_PROJECTIONS: &str = "
    DROP TABLE IF EXISTS recurring_schedules;
    DROP TABLE IF EXISTS effect_claims;
    DROP TABLE IF EXISTS effects;
    DROP TABLE IF EXISTS scheduled_events;
    DROP TABLE IF EXISTS deferred_publications;
    DROP TABLE IF EXISTS mail_consumed;
    DROP TABLE IF EXISTS watches;
    DROP TABLE IF EXISTS waits;
    DROP TABLE IF EXISTS locks;
    DROP TABLE IF EXISTS queue_claims;
    DROP TABLE IF EXISTS attempts;
    DROP TABLE IF EXISTS queue_items;
";

pub(super) fn open_connection(
    mut connection: Connection,
    file_backed: bool,
) -> Result<Dispatch, DispatchError> {
    connection
        .busy_timeout(BUSY_TIMEOUT)
        .map_err(|error| database_error("configure busy timeout", error))?;
    connection
        .pragma_update(None, "foreign_keys", true)
        .map_err(|error| database_error("enable foreign keys", error))?;
    if file_backed {
        let mode: String = connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(|error| database_error("read journal mode", error))?;
        if mode.to_lowercase() != "wal" {
            connection
                .pragma_update(None, "journal_mode", "WAL")
                .map_err(|error| database_error("enable WAL", error))?;
            let mode: String = connection
                .pragma_query_value(None, "journal_mode", |row| row.get(0))
                .map_err(|error| database_error("confirm WAL", error))?;
            if mode.to_lowercase() != "wal" {
                return Err(DispatchError::Database {
                    operation: "enable WAL",
                    source: format!("SQLite selected journal mode {mode:?}").into(),
                });
            }
        }
    }
    connection
        .pragma_update(None, "synchronous", "FULL")
        .map_err(|error| database_error("configure synchronous writes", error))?;
    initialize_schema(&mut connection)?;
    Ok(Dispatch { connection })
}

fn initialize_schema(connection: &mut Connection) -> Result<(), DispatchError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| database_error("begin schema check", error))?;
    let mut statement = transaction
        .prepare(
            "SELECT name FROM sqlite_schema
             WHERE type = 'table' AND substr(name, 1, 7) != 'sqlite_'
             ORDER BY name",
        )
        .map_err(|error| database_error("inspect schema", error))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| database_error("inspect schema", error))?;
    let mut tables = Vec::new();
    for row in rows {
        tables.push(row.map_err(|error| database_error("inspect schema", error))?);
    }
    drop(statement);

    if tables.is_empty() {
        transaction
            .execute_batch(CREATE_SCHEMA)
            .map_err(|error| database_error("create schema", error))?;
        transaction
            .execute(
                "INSERT INTO dispatch_schema (singleton, base_epoch, projection_epoch)
                 VALUES (1, ?1, ?2)",
                params![BASE_EPOCH, PROJECTION_EPOCH],
            )
            .map_err(|error| database_error("record schema epochs", error))?;
        transaction
            .execute_batch(CREATE_PROJECTIONS)
            .map_err(|error| database_error("create projections", error))?;
        transaction
            .execute_batch(CREATE_TRACE_SCHEMA)
            .map_err(|error| database_error("create trace schema", error))?;
        transaction
            .commit()
            .map_err(|error| database_error("commit schema", error))?;
        return Ok(());
    }
    if !has_table(&tables, "dispatch_schema") {
        return Err(DispatchError::MissingBaseSchema);
    }
    let epochs = transaction
        .query_row(
            "SELECT base_epoch, projection_epoch
             FROM dispatch_schema WHERE singleton = 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|error| database_error("read schema epoch", error))?;
    let Some((base_epoch, projection_epoch)) = epochs else {
        return Err(DispatchError::MissingBaseSchema);
    };
    if base_epoch != BASE_EPOCH {
        return Err(DispatchError::BaseSchemaEpoch {
            expected: BASE_EPOCH,
            actual: base_epoch,
        });
    }
    if !has_table(&tables, "journal_entries") {
        return Err(DispatchError::CorruptJournal {
            cursor: None,
            field: "journal_entries",
        });
    }
    // The projections of a store above this release's level are not safe to
    // read or to rebuild: the journal holds entries this release misreads.
    check_journal_level(&transaction)?;
    let mut projections_present = true;
    for expected in [
        "queue_items",
        "attempts",
        "queue_claims",
        "locks",
        "waits",
        "watches",
        "mail_consumed",
        "deferred_publications",
        "effects",
    ] {
        if !has_table(&tables, expected) {
            projections_present = false;
            break;
        }
    }
    // Projections hold nothing the journal does not, and the level check
    // above proved this release reads the whole journal. So a newer layout
    // is rebuilt like an older one: to go back to an older release is a new
    // projection of the same facts, not a conversion of data. A table only a
    // newer release knows is left alone; that release drops it when it opens
    // the store again and finds this release's epoch.
    if projection_epoch != PROJECTION_EPOCH || !projections_present {
        rebuild_projections_in_transaction(&transaction)?;
        transaction
            .execute(
                "UPDATE dispatch_schema SET projection_epoch = ?1 WHERE singleton = 1",
                params![PROJECTION_EPOCH],
            )
            .map_err(|error| database_error("record projection epoch", error))?;
    }
    transaction
        .execute_batch(CREATE_TRACE_SCHEMA)
        .map_err(|error| database_error("create trace schema", error))?;
    transaction
        .commit()
        .map_err(|error| database_error("commit schema check", error))?;
    Ok(())
}

fn has_table(tables: &[String], expected: &str) -> bool {
    for table in tables {
        if table == expected {
            return true;
        }
    }
    false
}
