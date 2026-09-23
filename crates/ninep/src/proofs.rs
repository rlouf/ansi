//! Kani proofs about decoding the frames a guest sends.
//!
//! Every request the guest writes to its socket reaches `rs9p`'s decoder as
//! untrusted bytes, so a panic there would take the host's 9P thread down with
//! it. These harnesses prove, for the variable-length fields a request
//! carries and every input up to a bound, that decoding returns a value or an
//! error and nothing else, and that those fields read back exactly as written.

use rs9p::Data;
use rs9p::serialize::{Decodable, Encodable};

fn decodes_totally<T: Decodable>() {
    let bytes: [u8; 8] = kani::any();
    let length: usize = kani::any();
    kani::assume(length <= bytes.len());
    let mut input = &bytes[..length];
    let _decoded = T::decode(&mut input);
}

/// Decoding a string from any input of up to eight bytes returns a value or
/// an error, never a panic, whatever length prefix the input claims.
///
/// Strings, name lists, and write payloads are the only request fields
/// whose size the sender states; every other field is a fixed-width integer
/// or a bitmask truncated to its known bits. Decoding whole messages
/// symbolically exhausts the solver, whose match over every message type is
/// the codec's largest function.
#[kani::proof]
#[kani::unwind(10)]
fn decoding_strings_is_total() {
    decodes_totally::<String>();
}

/// Decoding a walk's name list from any input of up to eight bytes returns a
/// value or an error, never a panic.
#[kani::proof]
#[kani::unwind(10)]
fn decoding_name_lists_is_total() {
    decodes_totally::<Vec<String>>();
}

/// Decoding a write payload from any input of up to eight bytes returns a
/// value or an error, never a panic.
#[kani::proof]
#[kani::unwind(10)]
fn decoding_payloads_is_total() {
    decodes_totally::<Data>();
}

fn any_name() -> String {
    let length: usize = kani::any();
    kani::assume(length <= 1);
    let bytes: [u8; 1] = kani::any();
    let bytes = &bytes[..length];
    kani::assume(bytes.is_ascii());
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn round_trips<T: Encodable + Decodable + PartialEq + std::fmt::Debug>(value: &T) {
    let mut bytes = Vec::new();
    let written = value.encode(&mut bytes).unwrap();
    assert_eq!(written, bytes.len());
    let mut input = bytes.as_slice();
    assert_eq!(&T::decode(&mut input).unwrap(), value);
    assert!(input.is_empty());
}

/// A walk's name list, the one counted list a request carries, reads back
/// exactly and consumes exactly what was written.
///
/// Every request is its type, its tag, and its fields encoded in order, so
/// a request round-trips when each field does. Whole messages are too large
/// for the solver: the codec's match over every message type exhausts
/// memory. The fixed-width integers are `byteorder`'s; the variable-length
/// fields are these.
#[kani::proof]
#[kani::unwind(8)]
fn name_lists_round_trip() {
    let count: usize = kani::any();
    kani::assume(count <= 2);
    let mut names = Vec::new();
    for _index in 0..count {
        names.push(any_name());
    }
    round_trips(&names);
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
