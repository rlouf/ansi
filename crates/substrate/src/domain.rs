//! Derived-identifier domains and their frozen derive-key contexts.
//!
//! Every context is fixed by `spec/substrate-v0.md`, which lists them all so
//! no implementation reuses a context another already owns.
//!
//! Objects and derivations separate their structured identities. The chain
//! domain identifies journal entries and deterministic runtime links. Content
//! bytes stay outside this enum because plain BLAKE3 makes equal bytes share
//! one address.

use crate::hash::Hash;

/// Selects one active derived-identifier namespace.
///
/// # Examples
///
/// ```
/// use ansi_substrate::Domain;
///
/// assert_ne!(Domain::Object.context(), Domain::Derivation.context());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Domain {
    /// Immutable substrate objects.
    Object,
    /// Substrate provenance edges.
    Derivation,
    /// Journal entries and deterministic runtime chain links.
    Chain,
    /// ansi fresh session names.
    SessionName,
}

impl Domain {
    /// Returns the domain's frozen derive-key context string.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi_substrate::Domain;
    ///
    /// assert_eq!(Domain::Object.context(), "ansi 2026-09 cas object");
    /// ```
    pub fn context(self) -> &'static str {
        match self {
            Domain::Object => "ansi 2026-09 cas object",
            Domain::Derivation => "ansi 2026-09 cas derivation",
            Domain::Chain => "ansi 2026-09 cas chain",
            Domain::SessionName => "ansi 2026-09 fresh session name",
        }
    }
}

/// Returns the derived identifier for identity bytes in one domain.
///
/// This is BLAKE3 derive-key mode with the domain's frozen context;
/// the same bytes produce different addresses in different domains,
/// which is the point.
///
/// # Examples
///
/// ```
/// use ansi_substrate::{derive, Domain};
///
/// let object_id = derive(Domain::Object, b"identity");
/// let chain_id = derive(Domain::Chain, b"identity");
/// assert_ne!(object_id, chain_id);
/// ```
pub fn derive(domain: Domain, input: &[u8]) -> Hash {
    let mut hasher = blake3::Hasher::new_derive_key(domain.context());
    hasher.update(input);
    Hash::from_bytes(*hasher.finalize().as_bytes())
}
