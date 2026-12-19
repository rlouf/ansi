//! Private SQLite persistence for journal-v0.

mod abandoned;
mod attempts;
mod cancellation;
mod consumers;
mod coordination;
pub use coordination::QueueLane;
mod effects;
mod error;
pub use error::DispatchError;
mod export;
pub use export::{JOURNAL_EXPORT_FORMAT, JournalExportRecord};
pub use resources::{MAX_WATCHES, MailScan};
mod journal;
mod projection;
mod release;
pub use release::{
    EntriesAfter, JOURNAL_LEVEL, RELEASE_STARTED_EVENT, Release, ReleaseEffect, StoreLayout,
};
mod resources;
mod routing;
mod schema;
mod sessions;
mod trace;

use self::error::database_error;
use self::schema::{BASE_EPOCH, BUSY_TIMEOUT, PROJECTION_EPOCH, open_connection};

use std::path::Path;
use std::time::Duration;

use ansi_journal::Event;
use rusqlite::Connection;
use serde_json::{Map, Value};

/// Owns one durable Dispatch database connection.
///
/// The connection is intentionally not exposed because journal writes and
/// later runtime projections must share one transaction owner.
pub struct Dispatch {
    connection: Connection,
}

impl Dispatch {
    /// Opens or creates a local Dispatch database at `path`.
    ///
    /// A non-empty database without the current Dispatch base epoch is
    /// rejected instead of being migrated as legacy runtime storage.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the database cannot be configured, its
    /// schema epoch is missing or unsupported, or its base tables are corrupt.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DispatchError> {
        let connection = Connection::open(path).map_err(|error| database_error("open", error))?;
        open_connection(connection, true)
    }

    /// Opens an existing current-schema store without initialization or repair.
    ///
    /// Interactive inspection fails promptly on contention instead of waiting
    /// for the writer timeout. Mutating operations on this handle fail in SQLite.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] for missing, locked, or incompatible stores.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let dispatch = ansi_dispatch::Dispatch::open_read_only("ansi.sqlite")?;
    /// let head = dispatch.head()?;
    /// # Ok::<(), ansi_dispatch::DispatchError>(())
    /// ```
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, DispatchError> {
        Self::open_read_only_with_timeout(path, Duration::ZERO)
    }

    /// Opens an existing current-schema store read-only for a long-lived
    /// reader that waits out the writer's checkpoints instead of failing on
    /// contention, as a server's reader pool does.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] for missing, locked, or incompatible stores.
    pub fn open_read_only_waiting(path: impl AsRef<Path>) -> Result<Self, DispatchError> {
        Self::open_read_only_with_timeout(path, BUSY_TIMEOUT)
    }

    fn open_read_only_with_timeout(
        path: impl AsRef<Path>,
        busy_timeout: Duration,
    ) -> Result<Self, DispatchError> {
        let connection =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|error| database_error("open read-only", error))?;
        connection
            .busy_timeout(busy_timeout)
            .map_err(|error| database_error("configure read-only timeout", error))?;
        let (base_epoch, projection_epoch) = connection
            .query_row(
                "SELECT base_epoch, projection_epoch FROM dispatch_schema WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(|error| database_error("read schema epoch", error))?;
        if base_epoch != BASE_EPOCH {
            return Err(DispatchError::BaseSchemaEpoch {
                expected: BASE_EPOCH,
                actual: base_epoch,
            });
        }
        release::check_journal_level(&connection)?;
        if projection_epoch != PROJECTION_EPOCH {
            return Err(DispatchError::ProjectionSchemaEpoch {
                expected: PROJECTION_EPOCH,
                actual: projection_epoch,
            });
        }
        Ok(Self { connection })
    }

    /// Creates an isolated in-memory Dispatch database.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when SQLite cannot initialize the schema.
    pub fn open_in_memory() -> Result<Self, DispatchError> {
        let connection = Connection::open_in_memory()
            .map_err(|error| database_error("open in-memory database", error))?;
        open_connection(connection, false)
    }
}

fn required_runtime_id(event: &Event, field: &'static str) -> Result<String, DispatchError> {
    required_payload_string(event, field, false)
}

fn required_payload_object(
    event: &Event,
    field: &'static str,
) -> Result<Map<String, Value>, DispatchError> {
    match event.payload.get(field) {
        Some(Value::Object(value)) => Ok(value.clone()),
        _ => Err(invalid_lifecycle(event, field)),
    }
}

fn invalid_lifecycle(event: &Event, field: &'static str) -> DispatchError {
    DispatchError::InvalidLifecycleEvent {
        event_id: event.id.clone(),
        field,
    }
}

fn required_payload_string(
    event: &Event,
    field: &'static str,
    allow_empty: bool,
) -> Result<String, DispatchError> {
    let Some(Value::String(value)) = event.payload.get(field) else {
        return Err(invalid_lifecycle(event, field));
    };
    if !allow_empty && value.is_empty() {
        return Err(invalid_lifecycle(event, field));
    }
    Ok(value.clone())
}

fn optional_payload_string(
    event: &Event,
    field: &'static str,
) -> Result<Option<String>, DispatchError> {
    match event.payload.get(field) {
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(Value::Null) => Ok(None),
        Some(_value) => Err(invalid_lifecycle(event, field)),
        None => Ok(None),
    }
}

fn validate_optional_runtime_id(
    event: &Event,
    field: &'static str,
    value: Option<&str>,
) -> Result<(), DispatchError> {
    if value == Some("") {
        return Err(invalid_lifecycle(event, field));
    }
    Ok(())
}

fn corrupt_projection(table: &'static str, field: &'static str) -> DispatchError {
    DispatchError::CorruptProjection { table, field }
}

fn positive_u64_projection(
    value: i64,
    table: &'static str,
    field: &'static str,
) -> Result<u64, DispatchError> {
    if value <= 0 {
        return Err(corrupt_projection(table, field));
    }
    Ok(value as u64)
}

fn nonnegative_u32_projection(
    value: i64,
    table: &'static str,
    field: &'static str,
) -> Result<u32, DispatchError> {
    if value < 0 || value > i64::from(u32::MAX) {
        return Err(corrupt_projection(table, field));
    }
    Ok(value as u32)
}
