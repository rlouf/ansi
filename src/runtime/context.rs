//! Provenance records for replacing the model-visible conversation.

use serde::{Deserialize, Serialize};

use crate::provider::conversation::Conversation;

const CONTEXT_TRANSFORM_ID_DOMAIN: &str = "ansi 2026-08 context transform";

/// Identifies one deterministic model-context replacement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContextTransformId(String);

impl ContextTransformId {
    /// Returns the domain-separated transform identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Replaces a model-visible conversation while retaining its exact source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextTransform {
    id: ContextTransformId,
    producer: String,
    version: String,
    source: Conversation,
    replacement: Conversation,
}

impl ContextTransform {
    /// Creates a deterministic context replacement record.
    #[must_use]
    pub fn new(
        producer: impl Into<String>,
        version: impl Into<String>,
        source: Conversation,
        replacement: Conversation,
    ) -> Self {
        let producer = producer.into();
        let version = version.into();
        let mut hasher = blake3::Hasher::new_derive_key(CONTEXT_TRANSFORM_ID_DOMAIN);
        hasher.update(producer.as_bytes());
        hasher.update(&[0]);
        hasher.update(version.as_bytes());
        hasher.update(&[0]);
        hasher.update(source.cursor().chain_digest().as_bytes());
        hasher.update(&[0]);
        hasher.update(replacement.cursor().chain_digest().as_bytes());
        let id = ContextTransformId(format!("ctx:{}", hasher.finalize().to_hex()));
        Self {
            id,
            producer,
            version,
            source,
            replacement,
        }
    }

    /// Returns the stable identity of this transform.
    #[must_use]
    pub const fn id(&self) -> &ContextTransformId {
        &self.id
    }

    /// Returns the component that produced the replacement.
    #[must_use]
    pub fn producer(&self) -> &str {
        &self.producer
    }

    /// Returns the producer-owned transformation version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Returns the exact model context replaced by this transform.
    #[must_use]
    pub const fn source(&self) -> &Conversation {
        &self.source
    }

    /// Returns the exact model context emitted by this transform.
    #[must_use]
    pub const fn replacement(&self) -> &Conversation {
        &self.replacement
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_commits_to_both_contexts_and_the_transformer() {
        let source = Conversation::new("original").expect("source");
        let replacement = Conversation::new("summary").expect("replacement");
        let first = ContextTransform::new("summarizer", "v1", source.clone(), replacement.clone());
        let same = ContextTransform::new("summarizer", "v1", source, replacement.clone());
        let changed = ContextTransform::new(
            "summarizer",
            "v2",
            Conversation::new("original").expect("source"),
            replacement,
        );

        assert_eq!(first.id(), same.id());
        assert_ne!(first.id(), changed.id());
    }
}
