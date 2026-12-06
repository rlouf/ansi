//! Event values, append outcomes, and backend-independent query filters.

pub use ansi_protocol::{DraftEvent, Event, EventFilter};
/// Reports whether append inserted a new event or resolved a duplicate.
///
/// # Examples
///
/// ```
/// let mut journal = ansi_journal::MemoryJournal::new();
/// let event = ansi_journal::Event {
///     id: "evt_example".to_owned(),
///     event_type: "example.created".to_owned(),
///     source: "example".to_owned(),
///     payload: serde_json::Map::new(),
///     idempotency_key: None,
///     caused_by: None,
///     session_id: None,
///     run_id: None,
///     turn_id: None,
///     timestamp_ms: 1,
///     cursor: None,
/// };
/// let outcome = journal.append(event).unwrap();
/// assert!(outcome.inserted);
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct AppendOutcome {
    /// Returns the inserted event or the previously stored duplicate.
    pub event: Event,
    /// Reports whether the journal grew.
    pub inserted: bool,
}
