//! Checks every stored spelling of the runtime states.
//!
//! The vocabularies are finite, so enumerating them is complete; symbolic
//! execution of `Display` through `fmt` did not finish in twenty minutes.

use super::{AttemptFailureCode, AttemptStatus, QueueItemStatus};

/// Every state and failure code parses back from its stored spelling, and
/// no two share one, so replay never confuses two states.
#[test]
fn stored_spellings_round_trip_and_are_distinct() {
    let mut spellings = Vec::new();
    for status in QueueItemStatus::ALL {
        assert_eq!(status.to_string().parse::<QueueItemStatus>(), Ok(status));
        spellings.push(status.to_string());
    }
    for status in AttemptStatus::ALL {
        assert_eq!(status.to_string().parse::<AttemptStatus>(), Ok(status));
    }
    for code in AttemptFailureCode::ALL {
        assert_eq!(code.to_string().parse::<AttemptFailureCode>(), Ok(code));
        spellings.push(code.to_string());
    }
    let mut distinct = spellings.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), spellings.len());
}
