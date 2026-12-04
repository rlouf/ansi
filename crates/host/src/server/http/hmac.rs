//! HMAC-SHA256 (RFC 2104) verification and constant-time comparison backed by
//! `hmac`, `sha2`, and `subtle` for webhook signatures and bearer tokens.

use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use subtle::ConstantTimeEq as _;

type HmacSha256 = Hmac<Sha256>;

/// Verifies a hex-encoded (case-insensitive) HMAC-SHA256 digest in constant time
/// using `hmac::Mac::verify_slice`.
pub(super) fn verify_hmac_sha256_hex(key: &[u8], message: &[u8], provided_hex: &str) -> bool {
    let Some(provided) = decode_hex_32(provided_hex) else {
        return false;
    };
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(message);
    mac.verify_slice(&provided).is_ok()
}

pub(super) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    bool::from(left.ct_eq(right))
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let (pairs, remainder) = bytes.as_chunks::<2>();
    debug_assert!(remainder.is_empty());
    let mut out = [0u8; 32];
    for (slot, &[hi, lo]) in out.iter_mut().zip(pairs) {
        *slot = (hex_nibble(hi)? << 4) | hex_nibble(lo)?;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4231_test_case_2_verifies_case_insensitively() {
        let expected = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
        assert!(verify_hmac_sha256_hex(
            b"Jefe",
            b"what do ya want for nothing?",
            expected
        ));
        assert!(verify_hmac_sha256_hex(
            b"Jefe",
            b"what do ya want for nothing?",
            &expected.to_ascii_uppercase()
        ));
        assert!(!verify_hmac_sha256_hex(b"Jefe", b"tampered", expected));
        assert!(!verify_hmac_sha256_hex(b"Jefe", b"x", "not-hex"));
    }

    #[test]
    fn long_key_hmac_sha256_hashes_key_first() {
        let key = vec![0xaa; 131];
        assert!(verify_hmac_sha256_hex(
            &key,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        ));
    }
}
