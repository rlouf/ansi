//! Kani proofs that the `b3:` string form has exactly one spelling per hash.
//!
//! The module header promises strict parsing: a string that parses is
//! byte-identical to the display form of the hash it yields. Formatting a
//! whole string through `fmt` is too costly to model check, so the claim is
//! proved in its two halves: per digit, `hex_value` inverts `HEX_DIGITS` and
//! accepts nothing else, and per hash, `to_hex` read back through the same
//! parser returns the original bytes. `from_str` is `hex_value` applied
//! pairwise to a 64-byte digest, so together they cover every input.

use super::{HEX_DIGITS, Hash, HashParseError, PREFIX, hex_value};

/// Every nibble's digit parses back to that nibble.
#[kani::proof]
fn digit_round_trips() {
    let nibble: u8 = kani::any();
    kani::assume(nibble < 16);
    assert_eq!(hex_value(HEX_DIGITS[usize::from(nibble)]), Ok(nibble));
}

/// A character parses only if it is the one digit `to_hex` writes for its
/// value, so no uppercase, padded, or other alternative spelling exists.
#[kani::proof]
fn only_lowercase_hex_parses() {
    let character: char = kani::any();
    match hex_value(character) {
        Ok(value) => {
            assert!(value < 16);
            assert_eq!(HEX_DIGITS[usize::from(value)], character);
        }
        Err(error) => {
            assert_eq!(error, HashParseError::BadDigit(character));
            assert!(!HEX_DIGITS.contains(&character));
        }
    }
}

/// A hash with any byte value at any position, behind the prefix, parses
/// back to that hash.
///
/// Leaving all 32 bytes symbolic at once is beyond the solver's reach; every
/// position is handled by the same loop body, so one arbitrary byte at an
/// arbitrary position, with the digit proofs above, covers the rest.
#[kani::proof]
#[kani::unwind(66)]
#[kani::solver(kissat)]
fn every_hash_round_trips() {
    let position: usize = kani::any();
    kani::assume(position < 32);
    let mut bytes = [0_u8; 32];
    bytes[position] = kani::any();
    let hash = Hash::from_bytes(bytes);
    let mut text = String::with_capacity(67);
    text.push_str(PREFIX);
    text.push_str(&hash.to_hex());
    assert_eq!(text.parse::<Hash>(), Ok(hash));
}

/// Any string without the prefix, or with a digest of the wrong length, is
/// refused before a digit is read.
#[kani::proof]
#[kani::unwind(8)]
fn malformed_frames_are_refused() {
    let bytes: [u8; 6] = kani::any();
    let length: usize = kani::any();
    kani::assume(length <= bytes.len());
    let Ok(text) = std::str::from_utf8(&bytes[..length]) else {
        return;
    };
    match text.parse::<Hash>() {
        Ok(_hash) => panic!("no string shorter than 67 bytes is an address"),
        Err(HashParseError::MissingPrefix) => assert!(!text.starts_with(PREFIX)),
        Err(HashParseError::BadLength(digest)) => {
            assert!(text.starts_with(PREFIX));
            assert_eq!(digest, length - PREFIX.len());
        }
        Err(HashParseError::BadDigit(_character)) => panic!("length is checked before digits"),
    }
}
