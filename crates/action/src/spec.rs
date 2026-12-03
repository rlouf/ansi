//! Typed action descriptors: schemas, effects, and delivery semantics.
//!
//! [`ActionSpec`] is the single source of truth used to generate CLI interfaces,
//! validate arguments, render discovery help, and hash action contracts into
//! the durable journal.

use std::io;

use ansi_substrate::{Hash, Object};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::ActionId;

/// Current wire schema version of [`ActionSpec`].
pub const ACTION_SPEC_VERSION: u32 = 1;

/// Semantic kind of effect an action is expected to perform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    /// Retrieve or inspect state without modifying it.
    Observe,
    /// Observe while advancing a cursor or consuming a stream/resource.
    Consume,
    /// Create a persistent or temporary resource.
    Create,
    /// Acquire a live resource or lease.
    Acquire,
    /// Change existing state.
    Mutate,
    /// Release an acquired resource or cancel live work.
    Release,
    /// Permanently remove persistent state.
    Destroy,
    /// Initiate work under another actor or child session.
    Delegate,
}

/// Trust/isolation scope affected by an [`Effect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectScope {
    /// Local workspace or scratch filesystem inside the VM.
    Workspace,
    /// ANSI runtime state (sessions, context, events, journal, leases).
    Runtime,
    /// An external system reached through a host-mediated adapter.
    External,
}

/// One declared effect of executing an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Effect {
    /// What kind of state transition or observation occurs.
    pub kind: EffectKind,
    /// Which trust boundary the effect crosses.
    pub scope: EffectScope,
}

impl Effect {
    /// Creates an effect with the given kind and scope.
    #[must_use]
    pub const fn new(kind: EffectKind, scope: EffectScope) -> Self {
        Self { kind, scope }
    }

    /// Shorthand for an external observation (e.g. searching Gmail or web).
    #[must_use]
    pub const fn external_observe() -> Self {
        Self::new(EffectKind::Observe, EffectScope::External)
    }

    /// Shorthand for an external mutation (e.g. creating a Linear issue).
    #[must_use]
    pub const fn external_mutate() -> Self {
        Self::new(EffectKind::Mutate, EffectScope::External)
    }

    /// Shorthand for an external permanent deletion.
    #[must_use]
    pub const fn external_destroy() -> Self {
        Self::new(EffectKind::Destroy, EffectScope::External)
    }

    /// Shorthand for a runtime observation (e.g. `journal.query`).
    #[must_use]
    pub const fn runtime_observe() -> Self {
        Self::new(EffectKind::Observe, EffectScope::Runtime)
    }

    /// Shorthand for a runtime state mutation (e.g. `context.compact`).
    #[must_use]
    pub const fn runtime_mutate() -> Self {
        Self::new(EffectKind::Mutate, EffectScope::Runtime)
    }
}

/// Retry and deduplication guarantees for an interrupted invocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverySemantics {
    /// Operation is inherently idempotent without a separate key.
    Idempotent,
    /// Requires a retry-stable key at the capability boundary.
    #[default]
    IdempotentWithKey,
    /// Delegates deduplication to the external connector.
    ConnectorDeduplicated,
    /// Allows another attempt with the same stable effect identity.
    AtLeastOnce,
    /// Treats an interrupted effect as ambiguous instead of retrying it.
    UnsafeToRetry,
}

/// Complete machine-readable descriptor of an action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionSpec {
    /// Descriptor format version ([`ACTION_SPEC_VERSION`]).
    #[serde(default = "default_version")]
    pub schema_version: u32,
    /// Stable canonical action identifier (`<group>.<name>`).
    pub id: ActionId,
    /// Human- and agent-readable summary of what the action does.
    pub description: String,
    /// JSON Schema validating the action's input payload.
    pub input_schema: Value,
    /// Optional JSON Schema describing the action's successful output payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Declared effects of executing this action.
    #[serde(default)]
    pub effects: Vec<Effect>,
    /// Retry / deduplication semantics.
    #[serde(default)]
    pub delivery: DeliverySemantics,
}

const fn default_version() -> u32 {
    ACTION_SPEC_VERSION
}

impl ActionSpec {
    /// Computes the canonical `ansi-substrate` content address of this
    /// descriptor so journal records can pin the exact contract version.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] when the descriptor cannot be encoded as
    /// canonical substrate JSON.
    pub fn content_address(&self) -> io::Result<Hash> {
        let serialized = serde_json::to_value(self).map_err(io::Error::other)?;
        let Value::Object(data) = serialized else {
            return Err(io::Error::other("action spec did not serialize as object"));
        };
        let mut envelope = Map::new();
        envelope.insert("spec".to_owned(), Value::Object(data));
        let object = Object {
            kind: "action-spec".to_owned(),
            schema: "ansi.action.spec.v1".to_owned(),
            data: envelope,
            links: Vec::new(),
        };
        object.content_address().map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn spec_round_trips_and_content_addresses_deterministically() {
        let spec = ActionSpec {
            schema_version: ACTION_SPEC_VERSION,
            id: "gmail.search_threads".parse().unwrap(),
            description: "Search Gmail threads.".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["query"],
                "properties": { "query": { "type": "string" } }
            }),
            output_schema: None,
            effects: vec![Effect::external_observe()],
            delivery: DeliverySemantics::IdempotentWithKey,
        };
        let encoded = serde_json::to_string(&spec).unwrap();
        let decoded: ActionSpec = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, spec);
        assert_eq!(
            spec.content_address().unwrap(),
            decoded.content_address().unwrap()
        );
    }
}
