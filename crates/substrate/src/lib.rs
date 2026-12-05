//! Defines content-addressed values and canonical JSON identities.
//!
//! This crate implements `spec/substrate-v0.md` verbatim, with the vectors in
//! `spec/vectors/substrate`. Every domain context is frozen by that
//! specification, so no implementation mints an identity another already owns.
//!
//! Exact content bytes use plain BLAKE3. Structured object, derivation, and
//! chain identities use BLAKE3 derive-key mode with one frozen context per
//! domain. Substrate values use the shared canonical JSON representation so
//! independently implemented mints remain byte-identical.

mod domain;
mod hash;
mod objects;

pub use domain::{Domain, derive};
pub use hash::{Hash, HashParseError, hash_bytes};
pub use objects::{CanonicalJsonError, Derivation, Object, ObjectId, canonical_json};
