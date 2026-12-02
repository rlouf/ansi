//! Durable key-value cursors for external journal stream consumers.
//!
//! External bridges (such as plugin listeners) tail `journal/stream` and
//! checkpoint their progress here so restarts resume without needing a
//! separate state database.

use rusqlite::{OptionalExtension, params};

use super::{Dispatch, DispatchError, database_error};

/// Validates a consumer name: non-empty, up to 128 ASCII letters, digits,
/// hyphens, underscores, or dots, not `.` or `..`.
fn validate_consumer_name(name: &str) -> Result<(), DispatchError> {
    if name.is_empty()
        || name.len() > 128
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        return Err(DispatchError::InvalidCoordinationInput {
            field: "consumer_name",
        });
    }
    Ok(())
}

impl Dispatch {
    /// Returns the stored cursor for `name`, or `0` when no checkpoint exists.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when `name` is invalid or SQLite fails.
    pub fn consumer_cursor(&self, name: &str) -> Result<u64, DispatchError> {
        validate_consumer_name(name)?;
        let stored: Option<i64> = self
            .connection
            .query_row(
                "SELECT cursor FROM consumer_cursors WHERE consumer_name = ?1",
                params![name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| database_error("read consumer cursor", error))?;
        let Some(cursor) = stored else {
            return Ok(0);
        };
        u64::try_from(cursor).map_err(|_error| DispatchError::CorruptProjection {
            table: "consumer_cursors",
            field: "cursor",
        })
    }

    /// Persists `cursor` as the latest checkpoint for `name`.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when `name` is invalid, `cursor` exceeds
    /// SQLite's signed 64-bit integer range, or SQLite fails.
    pub fn set_consumer_cursor(
        &mut self,
        name: &str,
        cursor: u64,
        now_ms: i64,
    ) -> Result<u64, DispatchError> {
        validate_consumer_name(name)?;
        let stored =
            i64::try_from(cursor).map_err(|_error| DispatchError::InvalidCoordinationInput {
                field: "consumer_cursor",
            })?;
        self.connection
            .execute(
                "INSERT INTO consumer_cursors (consumer_name, cursor, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(consumer_name) DO UPDATE SET
                    cursor = excluded.cursor,
                    updated_at = excluded.updated_at",
                params![name, stored, now_ms],
            )
            .map_err(|error| database_error("write consumer cursor", error))?;
        Ok(cursor)
    }

    /// Lists all stored `(consumer_name, cursor)` pairs in name order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when SQLite fails or a stored cursor is negative.
    pub fn list_consumer_cursors(&self) -> Result<Vec<(String, u64)>, DispatchError> {
        let mut statement = self
            .connection
            .prepare("SELECT consumer_name, cursor FROM consumer_cursors ORDER BY consumer_name")
            .map_err(|error| database_error("prepare consumer cursor list", error))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|error| database_error("read consumer cursors", error))?;
        let mut cursors = Vec::new();
        for row in rows {
            let (name, raw) =
                row.map_err(|error| database_error("decode consumer cursor", error))?;
            let cursor = u64::try_from(raw).map_err(|_error| DispatchError::CorruptProjection {
                table: "consumer_cursors",
                field: "cursor",
            })?;
            cursors.push((name, cursor));
        }
        Ok(cursors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumer_cursors_default_to_zero_and_round_trip() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        assert_eq!(dispatch.consumer_cursor("slack").unwrap(), 0);
        assert!(dispatch.list_consumer_cursors().unwrap().is_empty());

        assert_eq!(dispatch.set_consumer_cursor("slack", 42, 1000).unwrap(), 42);
        assert_eq!(dispatch.consumer_cursor("slack").unwrap(), 42);
        assert_eq!(dispatch.set_consumer_cursor("github", 7, 1001).unwrap(), 7);
        assert_eq!(dispatch.set_consumer_cursor("slack", 99, 1002).unwrap(), 99);
        assert_eq!(
            dispatch.list_consumer_cursors().unwrap(),
            vec![("github".to_owned(), 7), ("slack".to_owned(), 99)]
        );
        assert!(dispatch.consumer_cursor("").is_err());
        assert!(dispatch.consumer_cursor("../escape").is_err());
    }
}
