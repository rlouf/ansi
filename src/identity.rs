//! Derives every content identity in ansi from one canonical encoding.
//!
//! Identities are BLAKE3 hashes under a dated domain string. Structured
//! values are encoded as canonical CBOR (RFC 8949 map ordering) so an identity
//! never depends on serializer map order or on the JSON text layout. Each
//! appended part is length-prefixed, so concatenated parts cannot be confused.

use serde::Serialize;

/// Accumulates the parts of one domain-separated identity.
pub(crate) struct IdentityHasher {
    hasher: blake3::Hasher,
}

impl IdentityHasher {
    /// Starts an identity under a dated, purpose-specific domain.
    pub(crate) fn new(domain: &str) -> Self {
        Self {
            hasher: blake3::Hasher::new_derive_key(domain),
        }
    }

    /// Appends raw bytes as one delimited part.
    pub(crate) fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        self.hasher.update(&length.to_le_bytes());
        self.hasher.update(bytes);
        self
    }

    /// Appends text as one delimited part.
    pub(crate) fn text(&mut self, text: &str) -> &mut Self {
        self.bytes(text.as_bytes())
    }

    /// Appends a structured value through the canonical encoding.
    ///
    /// # Panics
    ///
    /// Panics when the value cannot be serialized, which only happens for
    /// types whose `Serialize` implementation is itself broken.
    pub(crate) fn canonical<T: Serialize>(&mut self, value: &T) -> &mut Self {
        let bytes = canonical_cbor(value).expect("identity inputs must serialize");
        self.bytes(&bytes)
    }

    /// Returns the lowercase hexadecimal identity.
    pub(crate) fn finish_hex(&self) -> String {
        self.hasher.finalize().to_hex().to_string()
    }

    /// Returns the raw identity bytes for chained digests.
    pub(crate) fn finish(&self) -> blake3::Hash {
        self.hasher.finalize()
    }
}

/// Encodes a value as canonical CBOR with map keys in RFC 8949 order.
///
/// # Errors
///
/// Returns the serializer's error when the value cannot be encoded.
pub(crate) fn canonical_cbor<T: Serialize>(value: &T) -> Result<Vec<u8>, ciborium::value::Error> {
    let mut value = ciborium::value::Value::serialized(value)?;
    canonicalize(&mut value);
    let mut bytes = Vec::new();
    ciborium::into_writer(&value, &mut bytes)
        .map_err(|error| ciborium::value::Error::Custom(error.to_string()))?;
    Ok(bytes)
}

fn canonicalize(value: &mut ciborium::value::Value) {
    if let Some((_tag, value)) = value.as_tag_mut() {
        canonicalize(value);
        return;
    }
    if let Some(values) = value.as_array_mut() {
        for value in values {
            canonicalize(value);
        }
        return;
    }
    let Some(entries) = value.as_map_mut() else {
        return;
    };
    for (key, value) in entries.iter_mut() {
        canonicalize(key);
        canonicalize(value);
    }
    entries.sort_by(|(left, _), (right, _)| {
        let left = ciborium::value::CanonicalValue::from(left.clone());
        let right = ciborium::value::CanonicalValue::from(right.clone());
        left.cmp(&right)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_cbor_ignores_map_insertion_order() {
        let mut forward = serde_json::Map::new();
        forward.insert("alpha".to_owned(), serde_json::json!(1));
        forward.insert("beta".to_owned(), serde_json::json!([1, 2]));
        let mut backward = serde_json::Map::new();
        backward.insert("beta".to_owned(), serde_json::json!([1, 2]));
        backward.insert("alpha".to_owned(), serde_json::json!(1));

        let forward = canonical_cbor(&serde_json::Value::Object(forward)).unwrap();
        let backward = canonical_cbor(&serde_json::Value::Object(backward)).unwrap();

        assert_eq!(forward, backward);
    }

    #[test]
    fn identity_parts_are_delimited_and_domain_separated() {
        let mut joined = IdentityHasher::new("ansi test");
        joined.text("ab").text("c");
        let mut split = IdentityHasher::new("ansi test");
        split.text("a").text("bc");
        let mut other_domain = IdentityHasher::new("ansi other");
        other_domain.text("ab").text("c");

        assert_ne!(joined.finish_hex(), split.finish_hex());
        assert_ne!(joined.finish_hex(), other_domain.finish_hex());
    }
}
