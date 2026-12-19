//! Records which release served a store.
//!
//! A release entry is a journal fact, so an export and an import keep it. It
//! indexes into no projection: a release that predates the entry skips its
//! `runtime.` type, and replay treats it the same way.

use ansi_journal::{Event, EventFilter};
use serde_json::{Map, Value};

use super::schema::{BASE_EPOCH, PROJECTION_EPOCH};
use super::{Dispatch, DispatchError};

/// Names the entry a release appends when it starts to serve a store.
pub const RELEASE_STARTED_EVENT: &str = "runtime.release.started";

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
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Release {
    /// Carries the ansi version of the build.
    pub ansi_version: String,
    /// Carries the layout of the journal tables.
    pub base_epoch: i64,
    /// Carries the layout of the projection tables.
    pub projection_epoch: i64,
}

impl Release {
    /// Describes the release this crate is built into.
    #[must_use]
    pub fn current() -> Self {
        Self {
            ansi_version: env!("CARGO_PKG_VERSION").to_owned(),
            base_epoch: BASE_EPOCH,
            projection_epoch: PROJECTION_EPOCH,
        }
    }

    fn from_payload(payload: &Map<String, Value>) -> Option<Self> {
        Some(Self {
            ansi_version: payload.get("ansi_version")?.as_str()?.to_owned(),
            base_epoch: payload.get("base_epoch")?.as_i64()?,
            projection_epoch: payload.get("projection_epoch")?.as_i64()?,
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
        payload
    }
}

impl Dispatch {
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
        let newest = self.list_events(&EventFilter {
            event_type: Some(RELEASE_STARTED_EVENT.to_owned()),
            limit: Some(1),
            newest_first: true,
            ..EventFilter::default()
        })?;
        Ok(newest
            .first()
            .and_then(|event| Release::from_payload(&event.payload)))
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
    fn an_undecodable_entry_reads_as_no_release() {
        let mut dispatch = Dispatch::open_in_memory().unwrap();
        dispatch
            .append_trusted_event(Event {
                id: "release_1".to_owned(),
                event_type: RELEASE_STARTED_EVENT.to_owned(),
                source: "ansi".to_owned(),
                payload: Map::new(),
                idempotency_key: None,
                caused_by: None,
                session_id: None,
                run_id: None,
                turn_id: None,
                timestamp_ms: 1,
                cursor: None,
            })
            .unwrap();

        assert_eq!(dispatch.last_release().unwrap(), None);
        assert!(dispatch.record_release(&Release::current(), 1).unwrap());
    }
}
