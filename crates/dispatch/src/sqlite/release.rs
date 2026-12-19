//! Records which release served a store.
//!
//! A release entry is a journal fact, so an export and an import keep it. It
//! indexes into no projection: a release that predates the entry skips its
//! `runtime.` type, and replay treats it the same way.

use std::path::Path;

use ansi_journal::Event;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value};

use super::journal::journal_head_cursor;
use super::schema::{BASE_EPOCH, BUSY_TIMEOUT, PROJECTION_EPOCH};
use super::{Dispatch, DispatchError, database_error};

/// Names the entry a release appends when it starts to serve a store.
pub const RELEASE_STARTED_EVENT: &str = "runtime.release.started";

/// The newest journal vocabulary this release reads and writes.
///
/// Raise it only when an older release would read a new entry incorrectly:
/// a new `runtime.` type that must feed a projection, or a changed meaning
/// of a field a projection reads. A type an older release can skip keeps the
/// level. A store records the highest level that served it, and a release
/// refuses a store above its own level.
pub const JOURNAL_LEVEL: i64 = 1;

/// The level of every store written before releases recorded one.
const FIRST_JOURNAL_LEVEL: i64 = 1;

/// Identifies a release by its version and by the store layout it writes.
///
/// Two builds with the same version and layout are the same release.
///
/// # Examples
///
/// ```
/// let release = ansi_dispatch::Release::current();
/// assert_eq!(release.ansi_version, env!("CARGO_PKG_VERSION"));
/// ```
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Release {
    /// Carries the ansi version of the build.
    pub ansi_version: String,
    /// Carries the layout of the journal tables.
    pub base_epoch: i64,
    /// Carries the layout of the projection tables.
    pub projection_epoch: i64,
    /// Carries the newest journal vocabulary the release reads and writes.
    pub journal_level: i64,
}

impl Release {
    /// Describes the release this crate is built into.
    #[must_use]
    pub fn current() -> Self {
        Self {
            ansi_version: env!("CARGO_PKG_VERSION").to_owned(),
            base_epoch: BASE_EPOCH,
            projection_epoch: PROJECTION_EPOCH,
            journal_level: JOURNAL_LEVEL,
        }
    }

    fn from_payload(payload: &Map<String, Value>) -> Option<Self> {
        Some(Self {
            ansi_version: payload.get("ansi_version")?.as_str()?.to_owned(),
            base_epoch: payload.get("base_epoch")?.as_i64()?,
            projection_epoch: payload.get("projection_epoch")?.as_i64()?,
            journal_level: recorded_level(payload)?,
        })
    }

    fn payload(&self) -> Map<String, Value> {
        let mut payload = Map::new();
        payload.insert(
            "ansi_version".to_owned(),
            Value::String(self.ansi_version.clone()),
        );
        payload.insert("base_epoch".to_owned(), Value::from(self.base_epoch));
        payload.insert(
            "projection_epoch".to_owned(),
            Value::from(self.projection_epoch),
        );
        payload.insert("journal_level".to_owned(), Value::from(self.journal_level));
        payload
    }
}

/// Reads the level of one release entry. An entry without the field comes
/// from a release that predates levels; any other shape is not a level.
fn recorded_level(payload: &Map<String, Value>) -> Option<i64> {
    match payload.get("journal_level") {
        None => Some(FIRST_JOURNAL_LEVEL),
        Some(level) => level.as_i64().filter(|level| *level >= FIRST_JOURNAL_LEVEL),
    }
}

/// Returns the highest journal level any release recorded in the store.
///
/// The level is a journal fact, so it survives an export and an import and
/// needs no table of its own. A store without a release entry is at the
/// first level.
pub(super) fn store_journal_level(connection: &Connection) -> Result<i64, DispatchError> {
    let mut statement = connection
        .prepare(
            "SELECT cursor, payload_bytes FROM journal_entries
             WHERE event_type = ?1 ORDER BY cursor",
        )
        .map_err(|error| database_error("read journal level", error))?;
    let rows = statement
        .query_map(params![RELEASE_STARTED_EVENT], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .map_err(|error| database_error("read journal level", error))?;
    let mut level = FIRST_JOURNAL_LEVEL;
    for row in rows {
        let (cursor, payload_bytes) =
            row.map_err(|error| database_error("read journal level", error))?;
        // A release entry whose level cannot be read may come from a release
        // above this one. Refuse it instead of guessing the first level.
        let recorded = serde_json::from_slice::<Map<String, Value>>(&payload_bytes)
            .ok()
            .and_then(|payload| recorded_level(&payload))
            .ok_or(DispatchError::CorruptJournal {
                cursor: u64::try_from(cursor).ok(),
                field: "journal_level",
            })?;
        level = level.max(recorded);
    }
    Ok(level)
}

fn last_release_in(connection: &Connection) -> Result<Option<Release>, DispatchError> {
    let payload_bytes = connection
        .query_row(
            "SELECT payload_bytes FROM journal_entries
             WHERE event_type = ?1 ORDER BY cursor DESC LIMIT 1",
            params![RELEASE_STARTED_EVENT],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()
        .map_err(|error| database_error("read last release", error))?;
    Ok(payload_bytes
        .and_then(|bytes| serde_json::from_slice::<Map<String, Value>>(&bytes).ok())
        .and_then(|payload| Release::from_payload(&payload)))
}

/// Describes what a store holds, for a release that has not opened it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StoreLayout {
    /// Carries the layout of the journal tables.
    pub base_epoch: i64,
    /// Carries the layout of the projection tables.
    pub projection_epoch: i64,
    /// Carries the highest journal level any release recorded.
    pub journal_level: i64,
    /// Counts the journal entries a rebuild replays.
    pub journal_entries: u64,
    /// Names the release that last recorded itself, when one did.
    pub last_release: Option<Release>,
}

/// Counts the journal entries after a cursor and names their sessions.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct EntriesAfter {
    /// Counts the entries.
    pub entries: u64,
    /// Lists the sessions the entries belong to, in order.
    pub sessions: Vec<String>,
}

/// States what a release does to a store when it starts to serve it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReleaseEffect {
    /// Explains why the release cannot open the store, when it cannot.
    pub refusal: Option<String>,
    /// Reports whether the release builds the projections again.
    pub rebuilds_projections: bool,
    /// Carries the journal level of the store once the release serves it.
    pub journal_level_after: i64,
    /// Reports whether the release on record can open the store afterwards.
    pub can_go_back: bool,
}

impl StoreLayout {
    /// States what `release` does to this store when it starts to serve it.
    ///
    /// The refusal is the one an open returns. To go back means that the
    /// release on record opens the store again after `release` has served
    /// it. That holds when `release` does not raise the journal level above
    /// the level of the release on record. A store without a record was
    /// last served by a release that refuses newer projections and knows no
    /// level, so it also needs the projection epoch to stay as it is.
    #[must_use]
    pub fn effect_of(&self, release: &Release) -> ReleaseEffect {
        let refusal = if self.base_epoch != release.base_epoch {
            Some(
                DispatchError::BaseSchemaEpoch {
                    expected: release.base_epoch,
                    actual: self.base_epoch,
                }
                .to_string(),
            )
        } else if self.journal_level > release.journal_level {
            Some(
                DispatchError::JournalLevel {
                    supported: release.journal_level,
                    actual: self.journal_level,
                }
                .to_string(),
            )
        } else {
            None
        };
        let rebuilds_projections = self.projection_epoch != release.projection_epoch;
        let can_go_back = refusal.is_none()
            && match &self.last_release {
                Some(previous) => release.journal_level <= previous.journal_level,
                None => !rebuilds_projections && release.journal_level <= FIRST_JOURNAL_LEVEL,
            };
        ReleaseEffect {
            refusal,
            rebuilds_projections,
            journal_level_after: self.journal_level.max(release.journal_level),
            can_go_back,
        }
    }
}

/// Refuses a store that a release above this one has served.
pub(super) fn check_journal_level(connection: &Connection) -> Result<(), DispatchError> {
    let actual = store_journal_level(connection)?;
    if actual > JOURNAL_LEVEL {
        return Err(DispatchError::JournalLevel {
            supported: JOURNAL_LEVEL,
            actual,
        });
    }
    Ok(())
}

impl Dispatch {
    /// Returns the highest journal level any release recorded in the store.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read or a release
    /// entry carries no readable level.
    pub fn journal_level(&self) -> Result<i64, DispatchError> {
        store_journal_level(&self.connection)
    }

    /// Returns the release that most recently recorded itself in the journal.
    ///
    /// A store written only by releases that predate the entry has none. An
    /// entry this release cannot decode also reads as none, so the release
    /// that serves the store next records itself.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read.
    pub fn last_release(&self) -> Result<Option<Release>, DispatchError> {
        last_release_in(&self.connection)
    }

    /// Describes the store at `path` without opening it for use.
    ///
    /// Reads through a read-only connection and applies none of the checks
    /// of an open, so it answers for a store this release would refuse and
    /// for one a running runtime owns. Nothing is created, rebuilt or
    /// written.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the file is missing, is not a Dispatch
    /// store, or cannot be read.
    pub fn inspect(path: impl AsRef<Path>) -> Result<StoreLayout, DispatchError> {
        let connection =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|error| database_error("open for inspection", error))?;
        connection
            .busy_timeout(BUSY_TIMEOUT)
            .map_err(|error| database_error("configure inspection timeout", error))?;
        let (base_epoch, projection_epoch) = connection
            .query_row(
                "SELECT base_epoch, projection_epoch FROM dispatch_schema WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(|error| database_error("read schema epoch", error))?;
        Ok(StoreLayout {
            base_epoch,
            projection_epoch,
            journal_level: store_journal_level(&connection)?,
            journal_entries: journal_head_cursor(&connection)?,
            last_release: last_release_in(&connection)?,
        })
    }

    /// Counts the journal entries of the store at `path` after `cursor`, and
    /// lists the sessions that they belong to, without opening the store for
    /// use. A person who goes back to a snapshot loses these entries.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the file is missing, is not a Dispatch
    /// store, or cannot be read.
    pub fn entries_after(
        path: impl AsRef<Path>,
        cursor: u64,
    ) -> Result<EntriesAfter, DispatchError> {
        let connection =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|error| database_error("open for inspection", error))?;
        connection
            .busy_timeout(BUSY_TIMEOUT)
            .map_err(|error| database_error("configure inspection timeout", error))?;
        let cursor = i64::try_from(cursor).unwrap_or(i64::MAX);
        let entries = connection
            .query_row(
                "SELECT COUNT(*) FROM journal_entries WHERE cursor > ?1",
                [cursor],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| database_error("count journal entries", error))?;
        let mut statement = connection
            .prepare(
                "SELECT DISTINCT session_id FROM journal_entries
                 WHERE cursor > ?1 AND session_id IS NOT NULL ORDER BY session_id",
            )
            .map_err(|error| database_error("prepare session read", error))?;
        let sessions = statement
            .query_map([cursor], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(|error| database_error("read sessions", error))?;
        Ok(EntriesAfter {
            entries: u64::try_from(entries).unwrap_or(0),
            sessions,
        })
    }

    /// Appends a release entry when `release` differs from the last one.
    ///
    /// A second start of the same release appends nothing, so the journal
    /// holds one entry for each change of release and not one for each start.
    /// Returns whether an entry was appended.
    ///
    /// The entry takes its id from its own cursor. The owner of the store
    /// records the release before it serves anything, so the id needs no
    /// generator and leaves the runtime's identities as they were.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal cannot be read or appended.
    pub fn record_release(
        &mut self,
        release: &Release,
        timestamp_ms: i64,
    ) -> Result<bool, DispatchError> {
        if self.last_release()?.as_ref() == Some(release) {
            return Ok(false);
        }
        let cursor = self.journal_cursor()?.saturating_add(1);
        let outcome = self.append_trusted_event(Event {
            id: format!("runtime_release_{cursor}"),
            event_type: RELEASE_STARTED_EVENT.to_owned(),
            source: "ansi".to_owned(),
            payload: release.payload(),
            idempotency_key: None,
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
            timestamp_ms,
            cursor: None,
        })?;
        Ok(outcome.inserted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_event(id: &str, payload: Map<String, Value>) -> Event {
        Event {
            id: id.to_owned(),
            event_type: RELEASE_STARTED_EVENT.to_owned(),
            source: "ansi".to_owned(),
            payload,
            idempotency_key: None,
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
            timestamp_ms: 1,
            cursor: None,
        }
    }

    fn release(version: &str) -> Release {
        Release {
            ansi_version: version.to_owned(),
            ..Release::current()
        }
    }

    #[test]
    fn a_new_store_records_its_first_release_once() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        assert_eq!(dispatch.last_release().unwrap(), None);

        let current = Release::current();
        assert!(dispatch.record_release(&current, 1).unwrap());
        assert!(!dispatch.record_release(&current, 1).unwrap());

        assert_eq!(dispatch.last_release().unwrap(), Some(current));
        assert_eq!(dispatch.journal_cursor().unwrap(), 1);
    }

    #[test]
    fn each_change_of_release_adds_one_entry() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        let older = release("0.1.0");
        let newer = release("0.2.0");

        assert!(dispatch.record_release(&older, 1).unwrap());
        assert!(dispatch.record_release(&newer, 1).unwrap());
        // To go back is a change of release too.
        assert!(dispatch.record_release(&older, 1).unwrap());

        assert_eq!(dispatch.last_release().unwrap(), Some(older));
        assert_eq!(dispatch.journal_cursor().unwrap(), 3);
    }

    #[test]
    fn a_release_entry_changes_no_projection() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        dispatch.record_release(&Release::current(), 1).unwrap();

        assert!(dispatch.list_queue_items().unwrap().is_empty());
        assert_eq!(dispatch.rebuild_projections().unwrap(), 1);
        assert!(dispatch.list_queue_items().unwrap().is_empty());
        assert_eq!(dispatch.last_release().unwrap(), Some(Release::current()));
    }

    #[test]
    fn an_entry_without_a_level_is_at_the_first_level() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        assert_eq!(dispatch.journal_level().unwrap(), 1);

        let mut payload = Release::current().payload();
        payload.remove("journal_level");
        dispatch
            .append_trusted_event(release_event("release_1", payload))
            .unwrap();

        assert_eq!(dispatch.journal_level().unwrap(), 1);
        assert_eq!(dispatch.last_release().unwrap(), Some(Release::current()));
    }

    #[test]
    fn the_level_of_a_store_is_the_highest_level_recorded() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        for (id, level) in [("release_1", 1), ("release_2", 3), ("release_3", 2)] {
            let release = Release {
                journal_level: level,
                ..Release::current()
            };
            dispatch
                .append_trusted_event(release_event(id, release.payload()))
                .unwrap();
        }

        assert_eq!(dispatch.journal_level().unwrap(), 3);
    }

    #[test]
    fn an_unreadable_level_is_refused_instead_of_guessed() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        let mut payload = Release::current().payload();
        payload.insert("journal_level".to_owned(), Value::String("two".to_owned()));
        dispatch
            .append_trusted_event(release_event("release_1", payload))
            .unwrap();

        let error = dispatch.journal_level().unwrap_err();
        assert_eq!(error.reason(), "corrupt_journal");
    }

    fn layout(last_release: Option<Release>) -> StoreLayout {
        StoreLayout {
            base_epoch: BASE_EPOCH,
            projection_epoch: PROJECTION_EPOCH,
            journal_level: JOURNAL_LEVEL,
            journal_entries: 3,
            last_release,
        }
    }

    #[test]
    fn the_same_release_changes_nothing_and_can_go_back() {
        let effect = layout(Some(Release::current())).effect_of(&Release::current());
        assert_eq!(
            effect,
            ReleaseEffect {
                refusal: None,
                rebuilds_projections: false,
                journal_level_after: JOURNAL_LEVEL,
                can_go_back: true,
            }
        );
    }

    #[test]
    fn a_newer_projection_layout_rebuilds_and_can_go_back() {
        let newer = Release {
            projection_epoch: PROJECTION_EPOCH + 1,
            ..Release::current()
        };
        let effect = layout(Some(Release::current())).effect_of(&newer);
        assert!(effect.refusal.is_none());
        assert!(effect.rebuilds_projections);
        assert!(effect.can_go_back);
    }

    #[test]
    fn a_higher_journal_level_cannot_go_back() {
        let newer = Release {
            journal_level: JOURNAL_LEVEL + 1,
            ..Release::current()
        };
        let effect = layout(Some(Release::current())).effect_of(&newer);
        assert!(effect.refusal.is_none());
        assert_eq!(effect.journal_level_after, JOURNAL_LEVEL + 1);
        assert!(!effect.can_go_back);
    }

    #[test]
    fn a_store_without_a_record_goes_back_only_with_the_same_projections() {
        assert!(layout(None).effect_of(&Release::current()).can_go_back);
        let newer = Release {
            projection_epoch: PROJECTION_EPOCH + 1,
            ..Release::current()
        };
        assert!(!layout(None).effect_of(&newer).can_go_back);
    }

    #[test]
    fn a_release_that_cannot_open_the_store_gives_the_refusal_of_an_open() {
        let other_base = StoreLayout {
            base_epoch: BASE_EPOCH + 1,
            ..layout(None)
        };
        let effect = other_base.effect_of(&Release::current());
        assert!(effect.refusal.unwrap().contains("base schema epoch"));
        assert!(!effect.can_go_back);

        let above = StoreLayout {
            journal_level: JOURNAL_LEVEL + 1,
            ..layout(None)
        };
        let effect = above.effect_of(&Release::current());
        assert!(effect.refusal.unwrap().contains("journal level 2"));
        assert!(!effect.can_go_back);
    }

    #[test]
    fn an_undecodable_entry_reads_as_no_release() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        dispatch
            .append_trusted_event(release_event("release_1", Map::new()))
            .unwrap();

        assert_eq!(dispatch.last_release().unwrap(), None);
        assert!(dispatch.record_release(&Release::current(), 1).unwrap());
    }
}
