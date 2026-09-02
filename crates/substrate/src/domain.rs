//! Derived-identifier domains and their frozen derive-key contexts.
//!
//! The `zeta-os` contexts are fixed by `spec/substrate-v0.md`. The `ansi`
//! contexts are ansi's own identities, listed in the same specification so
//! neither runtime can reuse a context the other already owns.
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
    /// ansi external effects, keyed by attempt and tool-call position.
    Effect,
    /// ansi exact model attempts: request, domain, schema mode, skill digests.
    ModelAttempt,
    /// ansi exact provider outputs.
    ModelOutput,
    /// ansi model-visible context replacements.
    ContextTransform,
    /// ansi conversation prefix chain digests.
    ConversationChain,
    /// ansi exact provider request payloads.
    ProviderPayload,
    /// ansi session workspace namespaces, from the canonical root's OS bytes.
    Workspace,
    /// ansi session writer leases and lock files.
    WriterLease,
    /// ansi discovered skill manifests.
    SkillManifest,
    /// ansi selected skill catalogs.
    SkillCatalog,
    /// ansi skill resource reads.
    SkillResource,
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
    /// assert_eq!(Domain::Object.context(), "zeta-os 2026-08 cas object");
    /// ```
    pub fn context(self) -> &'static str {
        match self {
            Domain::Object => "zeta-os 2026-08 cas object",
            Domain::Derivation => "zeta-os 2026-08 cas derivation",
            Domain::Chain => "zeta-os 2026-08 cas chain",
            Domain::Effect => "ansi 2026-08 external effect",
            Domain::ModelAttempt => "ansi 2026-08 model attempt v2",
            Domain::ModelOutput => "ansi 2026-08 model output",
            Domain::ContextTransform => "ansi 2026-08 context transform",
            Domain::ConversationChain => "ansi 2026-09 conversation chain",
            Domain::ProviderPayload => "ansi 2026-08 provider request payload",
            Domain::Workspace => "ansi 2026-08 session workspace namespace",
            Domain::WriterLease => "ansi 2026-08 session writer lease",
            Domain::SkillManifest => "ansi 2026-08 skill manifest v1",
            Domain::SkillCatalog => "ansi 2026-08 skill catalog v1",
            Domain::SkillResource => "ansi 2026-08 skill resource v1",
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
