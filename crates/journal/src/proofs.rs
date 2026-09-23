//! Kani proofs that the reference journal and its verifier agree.
//!
//! `verify` is what a reader trusts, and `MemoryJournal::append` is the
//! reference every backend is measured against. If an append sequence could
//! produce a journal that fails verification, or a reordered or repeated
//! journal could pass, the chain would not mean what `journal-v0` says.
//!
//! The properties proved here hold whatever the hash function is, so BLAKE3
//! is replaced by a cheap stand-in: its security is BLAKE3's concern, and
//! symbolic execution of it would decide nothing about this crate. For the
//! same reason `entry_address` is replaced by a stand-in over the fields it
//! covers: rendering the canonical chain bytes, hex addresses included, is
//! what exhausts the solver, and those bytes are pinned by
//! `spec/vectors/journal/chain.json` instead.

use ansi_substrate::{Domain, Hash};
use serde_json::Map;

use crate::chain::{HeadExpectation, verify};
use crate::error::{AppendError, VerificationErrorKind};
use crate::event::Event;
use crate::memory::MemoryJournal;

const IDS: [&str; 3] = ["evt_a", "evt_b", "evt_c"];
const KEYS: [Option<&str>; 3] = [None, Some("key_a"), Some("key_b")];
const STEPS: usize = 3;

fn stand_in_hash(bytes: &[u8]) -> Hash {
    let mut state = [0_u8; 32];
    for (index, byte) in bytes.iter().enumerate() {
        state[index % 32] = state[index % 32].wrapping_mul(31).wrapping_add(*byte);
    }
    Hash::from_bytes(state)
}

fn stand_in_derive(_domain: Domain, input: &[u8]) -> Hash {
    stand_in_hash(input)
}

fn stand_in_entry_address(
    event: &Event,
    payload_address: &Hash,
    previous_address: Option<&Hash>,
) -> Result<Hash, AppendError> {
    crate::chain::validate_identity_fields(event)?;
    let mut bytes = event.id.as_bytes().to_vec();
    bytes.extend_from_slice(&event.cursor.unwrap_or(0).to_le_bytes());
    bytes.extend_from_slice(payload_address.as_bytes());
    if let Some(previous) = previous_address {
        bytes.extend_from_slice(previous.as_bytes());
    }
    Ok(stand_in_hash(&bytes))
}

fn any_event() -> Event {
    let id: usize = kani::any();
    kani::assume(id < IDS.len());
    let key: usize = kani::any();
    kani::assume(key < KEYS.len());
    Event {
        id: IDS[id].to_owned(),
        event_type: "example.created".to_owned(),
        source: "example".to_owned(),
        payload: Map::new(),
        idempotency_key: KEYS[key].map(str::to_owned),
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms: 1,
        cursor: None,
    }
}

fn any_journal() -> MemoryJournal {
    let mut journal = MemoryJournal::new();
    for _step in 0..STEPS {
        let event = any_event();
        let before = journal.entries().len();
        let outcome = journal.append(event.clone()).unwrap();
        if outcome.inserted {
            assert_eq!(journal.entries().len(), before + 1);
            assert_eq!(outcome.event.cursor, Some(before as u64 + 1));
        } else {
            // A duplicate returns the event already retained under the same
            // id or idempotency key, and appends nothing.
            assert_eq!(journal.entries().len(), before);
            let retained = outcome.event.cursor.unwrap();
            assert!(retained >= 1 && retained <= before as u64);
            let same_id = outcome.event.id == event.id;
            let same_key = event.idempotency_key.is_some()
                && outcome.event.idempotency_key == event.idempotency_key;
            assert!(same_id || same_key);
        }
    }
    journal
}

/// Every journal the reference builds verifies against its own head, with
/// cursors `1..=n` and no repeated id or idempotency key.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(ansi_substrate::hash_bytes, stand_in_hash)]
#[kani::stub(ansi_substrate::derive, stand_in_derive)]
#[kani::stub(crate::chain::entry_address, stand_in_entry_address)]
fn appended_journals_verify() {
    let journal = any_journal();
    let entries = journal.entries();
    let report = verify(entries, HeadExpectation::Exact(journal.head().as_ref())).unwrap();
    assert_eq!(report.entries_checked, entries.len());
    assert_eq!(report.head, journal.head());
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

/// Swapping any two retained entries is caught, whatever the hash.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(ansi_substrate::hash_bytes, stand_in_hash)]
#[kani::stub(ansi_substrate::derive, stand_in_derive)]
#[kani::stub(crate::chain::entry_address, stand_in_entry_address)]
fn reordered_journals_fail() {
    let journal = any_journal();
    let mut entries = journal.entries().to_vec();
    let first: usize = kani::any();
    let second: usize = kani::any();
    kani::assume(first < second && second < entries.len());
    entries.swap(first, second);
    let error = verify(&entries, HeadExpectation::Unanchored).unwrap_err();
    assert!(matches!(
        error.kind,
        VerificationErrorKind::CursorOrder { .. }
    ));
    assert_eq!(error.entries_checked, first);
}

/// Replaying a retained entry a second time is caught, whatever the hash.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(ansi_substrate::hash_bytes, stand_in_hash)]
#[kani::stub(ansi_substrate::derive, stand_in_derive)]
#[kani::stub(crate::chain::entry_address, stand_in_entry_address)]
fn repeated_entries_fail() {
    let journal = any_journal();
    let mut entries = journal.entries().to_vec();
    let repeated: usize = kani::any();
    kani::assume(repeated < entries.len());
    entries.push(entries[repeated].clone());
    assert!(verify(&entries, HeadExpectation::Unanchored).is_err());
}

/// Dropping any entry is caught against the trusted head: in the middle it
/// breaks its successor's link, at the end the head no longer matches. The
/// one assumption is the hash's job, that an entry's address differs from
/// its predecessor's.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(ansi_substrate::hash_bytes, stand_in_hash)]
#[kani::stub(ansi_substrate::derive, stand_in_derive)]
#[kani::stub(crate::chain::entry_address, stand_in_entry_address)]
fn truncated_journals_fail_against_their_head() {
    let journal = any_journal();
    let mut entries = journal.entries().to_vec();
    let dropped: usize = kani::any();
    kani::assume(dropped < entries.len());
    let removed = entries.remove(dropped);
    kani::assume(Some(removed.entry_address) != removed.previous_address);
    let head = journal.head();
    assert!(verify(&entries, HeadExpectation::Exact(head.as_ref())).is_err());
}
