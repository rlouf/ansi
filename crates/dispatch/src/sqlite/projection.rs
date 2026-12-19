//! Rebuilds the event-sourced projections by replaying the journal.
//!
//! Projections are derived state; replay is how a store with a stale or missing
//! projection epoch recovers them without losing a journal fact.

use ansi_journal::{Event, HeadExpectation, verify};
use rusqlite::{Connection, TransactionBehavior, params};

use super::attempts::index_attempt;
use super::effects::index_effect;
use super::journal::load_entries;
use super::resources::{
    index_deferred_publication, index_mailbox_consumed, index_wait, index_watch,
};
use super::routing::{
    index_pending_queue_item, index_queue_item, index_queue_item_cancel_requested,
};
use super::schema::{CREATE_PROJECTIONS, DROP_PROJECTIONS, PROJECTION_EPOCH};
use super::{Dispatch, DispatchError, database_error};

impl Dispatch {
    /// Rebuilds every event-sourced projection from the ordered journal.
    ///
    /// Live claims and locks are coordination state, so rebuild discards them.
    /// A replayed claimed item becomes pending when still unbound and available
    /// when already bound. Historical running attempts remain running.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when schema reset, journal decoding, lifecycle
    /// validation, or replay fails.
    pub fn rebuild_projections(&mut self) -> Result<usize, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| database_error("begin projection rebuild", error))?;
        let replayed = rebuild_projections_in_transaction(&transaction)?;
        transaction
            .execute(
                "UPDATE dispatch_schema SET projection_epoch = ?1 WHERE singleton = 1",
                params![PROJECTION_EPOCH],
            )
            .map_err(|error| database_error("record projection epoch", error))?;
        transaction
            .commit()
            .map_err(|error| database_error("commit projection rebuild", error))?;
        Ok(replayed)
    }
}

pub(super) fn index_event(connection: &Connection, event: &Event) -> Result<(), DispatchError> {
    if event.event_type.starts_with("runtime.effect.") {
        return index_effect(connection, event);
    }
    if event.event_type.starts_with("runtime.wait.") {
        return index_wait(connection, event);
    }
    if event.event_type.starts_with("runtime.watch.") {
        return index_watch(connection, event);
    }
    if event.event_type == "runtime.mailbox.consumed" {
        return index_mailbox_consumed(connection, event);
    }
    if event
        .event_type
        .starts_with("runtime.deferred_publication.")
    {
        return index_deferred_publication(connection, event);
    }
    if event.event_type == "runtime.queue_item.cancel_requested" {
        return index_queue_item_cancel_requested(connection, event);
    }
    if event.event_type.starts_with("runtime.queue_item.") {
        return index_queue_item(connection, event);
    }
    if event.event_type.starts_with("runtime.attempt.") {
        return index_attempt(connection, event);
    }
    if is_queueable_event(event) {
        index_pending_queue_item(connection, event)?;
    }
    Ok(())
}

fn is_queueable_event(event: &Event) -> bool {
    for prefix in ["runtime.", "ansi."] {
        if event.event_type.starts_with(prefix) {
            return false;
        }
    }
    true
}

/// Names the tables [`DROP_PROJECTIONS`] removes.
fn projection_tables() -> Vec<&'static str> {
    DROP_PROJECTIONS
        .lines()
        .filter_map(|line| line.trim().strip_prefix("DROP TABLE IF EXISTS "))
        .map(|name| name.trim_end_matches(';'))
        .collect()
}

/// Drops the tables of a newer release that reference a projection table.
///
/// A table with a foreign key into a projection cannot outlive it, so it is
/// a projection too, and the release that knows it builds it again. Left in
/// place, its rows would make the drop of the table they reference fail and
/// a person could not go back to this release. Any other table this release
/// does not know stays as it is.
fn drop_tables_derived_from_projections(connection: &Connection) -> Result<(), DispatchError> {
    let failed = |error| database_error("drop newer projections", error);
    let known = projection_tables();
    let mut statement = connection
        .prepare(
            "SELECT name FROM sqlite_schema
             WHERE type = 'table' AND substr(name, 1, 7) != 'sqlite_'",
        )
        .map_err(failed)?;
    let tables = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(failed)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(failed)?;
    drop(statement);

    let mut references: Vec<(String, Vec<String>)> = Vec::new();
    for table in tables {
        if known.contains(&table.as_str()) {
            continue;
        }
        let mut statement = connection
            .prepare("SELECT \"table\" FROM pragma_foreign_key_list(?1)")
            .map_err(failed)?;
        let parents = statement
            .query_map(params![table], |row| row.get::<_, String>(0))
            .map_err(failed)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(failed)?;
        references.push((table, parents));
    }

    // Follow the references to a fixed point: a table that references a
    // derived table is derived as well.
    let mut derived: Vec<String> = Vec::new();
    loop {
        let before = derived.len();
        for (table, parents) in &references {
            if derived.contains(table) {
                continue;
            }
            if parents
                .iter()
                .any(|parent| known.contains(&parent.as_str()) || derived.contains(parent))
            {
                derived.push(table.clone());
            }
        }
        if derived.len() == before {
            break;
        }
    }

    // A table drops only after the tables that reference its rows. Try each
    // one until a pass drops nothing.
    while !derived.is_empty() {
        let before = derived.len();
        let mut last_error = None;
        derived.retain(|table| {
            let quoted = table.replace('"', "\"\"");
            match connection.execute_batch(&format!("DROP TABLE \"{quoted}\"")) {
                Ok(()) => false,
                Err(error) => {
                    last_error = Some(error);
                    true
                }
            }
        });
        if derived.len() == before {
            return Err(failed(
                last_error.expect("a table that stays failed to drop"),
            ));
        }
    }
    Ok(())
}

pub(super) fn rebuild_projections_in_transaction(
    connection: &Connection,
) -> Result<usize, DispatchError> {
    let entries = load_entries(connection, false)?;
    verify(&entries, HeadExpectation::Unanchored).map_err(DispatchError::Verification)?;
    drop_tables_derived_from_projections(connection)?;
    connection
        .execute_batch(DROP_PROJECTIONS)
        .map_err(|error| database_error("drop projections", error))?;
    connection
        .execute_batch(CREATE_PROJECTIONS)
        .map_err(|error| database_error("create projections", error))?;
    for entry in &entries {
        if entry.event.event_type == "runtime.queue_item.claimed" {
            connection
                .execute(
                    "UPDATE queue_items SET status = 'available'
                     WHERE queue_item_id = ?1 AND status = 'claimed'",
                    params![
                        entry
                            .event
                            .payload
                            .get("queue_item_id")
                            .and_then(serde_json::Value::as_str)
                    ],
                )
                .map_err(|error| database_error("replay renewed queue ownership", error))?;
        }
        index_event(connection, &entry.event)?;
    }
    connection
        .execute(
            "UPDATE queue_items
             SET status = CASE
                    WHEN target_agent = '' THEN 'pending'
                    ELSE 'available'
                 END
             WHERE status = 'claimed'",
            [],
        )
        .map_err(|error| database_error("recover claimed queue items", error))?;
    connection
        .execute(
            "UPDATE attempts SET claim_token = NULL, heartbeat_at = NULL",
            [],
        )
        .map_err(|error| database_error("clear replayed attempt ownership", error))?;
    connection
        .execute(
            "UPDATE deferred_publications SET status = 'pending' WHERE status = 'claimed'",
            [],
        )
        .map_err(|error| database_error("recover claimed deferred publications", error))?;
    Ok(entries.len())
}
