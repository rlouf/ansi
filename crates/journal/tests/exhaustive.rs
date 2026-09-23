//! Every short append history agrees with the verifier, and every tampering
//! of one is caught.
//!
//! `verify` is what a reader trusts, and `MemoryJournal::append` is the
//! reference every backend is measured against. Events here differ only in
//! id and idempotency key, the two fields duplicate resolution reads, so
//! every history of up to four appends over three ids and three key choices
//! is enumerated: 7,381 histories. For each, the journal must verify against
//! its own head, and swapping, repeating, or dropping any entry must fail.

use ansi_journal::{Event, HeadExpectation, JournalEntry, MemoryJournal, verify};
use serde_json::Map;

const IDS: [&str; 3] = ["evt_a", "evt_b", "evt_c"];
const KEYS: [Option<&str>; 3] = [None, Some("key_a"), Some("key_b")];
const APPENDS: usize = 4;

fn event(id: &str, key: Option<&str>) -> Event {
    Event {
        id: id.to_owned(),
        event_type: "example.created".to_owned(),
        source: "example".to_owned(),
        payload: Map::new(),
        idempotency_key: key.map(str::to_owned),
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms: 1,
        cursor: None,
    }
}

/// Every sequence of up to `APPENDS` events drawn from `IDS` × `KEYS`.
fn every_history() -> Vec<Vec<Event>> {
    let mut choices = Vec::new();
    for id in IDS {
        for key in KEYS {
            choices.push(event(id, key));
        }
    }
    let mut histories = vec![Vec::new()];
    let mut layer: Vec<Vec<Event>> = vec![Vec::new()];
    for _append in 0..APPENDS {
        let mut next = Vec::new();
        for history in &layer {
            for choice in &choices {
                let mut longer = history.clone();
                longer.push(choice.clone());
                next.push(longer);
            }
        }
        histories.extend(next.iter().cloned());
        layer = next;
    }
    histories
}

fn replay(history: &[Event]) -> MemoryJournal {
    let mut journal = MemoryJournal::new();
    for event in history {
        let before = journal.entries().len();
        let outcome = journal.append(event.clone()).unwrap();
        if outcome.inserted {
            assert_eq!(journal.entries().len(), before + 1);
            assert_eq!(outcome.event.cursor, Some(before as u64 + 1));
        } else {
            // A duplicate returns the event already retained under the same
            // id or idempotency key, and appends nothing.
            assert_eq!(journal.entries().len(), before);
            let same_id = outcome.event.id == event.id;
            let same_key = event.idempotency_key.is_some()
                && outcome.event.idempotency_key == event.idempotency_key;
            assert!(same_id || same_key);
        }
    }
    journal
}

#[test]
fn appended_journals_verify_against_their_head() {
    for history in every_history() {
        let journal = replay(&history);
        let entries = journal.entries();
        let head = journal.head();
        let report = verify(entries, HeadExpectation::Exact(head.as_ref())).unwrap();
        assert_eq!(report.entries_checked, entries.len());
        assert_eq!(report.head, head);
        for (index, entry) in entries.iter().enumerate() {
            assert_eq!(entry.event.cursor, Some(index as u64 + 1));
            for earlier in &entries[..index] {
                assert_ne!(earlier.event.id, entry.event.id);
                if entry.event.idempotency_key.is_some() {
                    assert_ne!(earlier.event.idempotency_key, entry.event.idempotency_key);
                }
            }
        }
    }
}

#[test]
fn tampered_journals_fail() {
    for history in every_history() {
        let journal = replay(&history);
        let entries: &[JournalEntry] = journal.entries();
        let head = journal.head();
        for first in 0..entries.len() {
            for second in first + 1..entries.len() {
                let mut swapped = entries.to_vec();
                swapped.swap(first, second);
                // Caught at the first swapped position: by cursor order, or at
                // the front, where a retained journal may start at any cursor,
                // by its link to the missing predecessor.
                let error = verify(&swapped, HeadExpectation::Unanchored).unwrap_err();
                assert_eq!(error.entries_checked, first);
            }
            let mut repeated = entries.to_vec();
            repeated.push(entries[first].clone());
            assert!(verify(&repeated, HeadExpectation::Unanchored).is_err());
            let mut dropped = entries.to_vec();
            dropped.remove(first);
            assert!(verify(&dropped, HeadExpectation::Exact(head.as_ref())).is_err());
        }
    }
}
