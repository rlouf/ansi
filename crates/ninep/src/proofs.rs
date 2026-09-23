//! Kani proof about the payloads a guest writes.
//!
//! Every request the guest writes to its socket reaches `rs9p`'s codec. A
//! write's payload is the one field whose bytes the host passes on verbatim,
//! so it must read back exactly as written. Decoding whole messages, and
//! decoding strings and name lists from arbitrary bytes, exhausts the
//! solver on this codec: its `read_to_end` and UTF-8 validation are beyond
//! CBMC in fifteen gigabytes. `tests/codec.rs` covers the one decoding
//! hazard that search turned up, allocation driven by a length prefix.

use rs9p::Data;
use rs9p::serialize::{Decodable, Encodable};

fn round_trips<T: Encodable + Decodable + PartialEq + std::fmt::Debug>(value: &T) {
    let mut bytes = Vec::new();
    let written = value.encode(&mut bytes).unwrap();
    assert_eq!(written, bytes.len());
    let mut input = bytes.as_slice();
    assert_eq!(&T::decode(&mut input).unwrap(), value);
    assert!(input.is_empty());
}

/// A write's payload reads back exactly and consumes exactly what was
/// written.
#[kani::proof]
#[kani::unwind(8)]
fn payloads_round_trip() {
    let length: usize = kani::any();
    kani::assume(length <= 4);
    let data: [u8; 4] = kani::any();
    round_trips(&Data(data[..length].to_vec()));
}
