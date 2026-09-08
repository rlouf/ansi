//! Capability declarations, validated calls, and execution boundaries.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use ansi_journal::DraftEvent;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::AgentError;
use crate::model::AbortSignal;
use crate::trace::TraceBatch;

/// Resolves one capability execution at an injected runtime boundary.
pub type CapabilityFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Map<String, Value>, AgentError>> + 'a>>;

/// Identifies one canonical capability independently of its model-facing name.
///
/// # Examples
///
/// ```
/// let id: ansi_agent::CapabilityId = "web_search".parse().unwrap();
/// assert_eq!(id.as_str(), "web_search");
/// assert_eq!(id.model_name(), "web_search");
/// ```
#[derive(Clone, Debug, Deserialize, Hash, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct CapabilityId(String);

impl CapabilityId {
    /// Returns the complete canonical capability id.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the model-facing name after a namespace prefix.
    pub fn model_name(&self) -> &str {
        match self.0.split_once('.') {
            Some((_provider, name)) => name,
            None => self.0.as_str(),
        }
    }
}

impl fmt::Display for CapabilityId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::str::FromStr for CapabilityId {
    type Err = AgentError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if !valid_capability_id(value) {
            return Err(AgentError::invocation(
                "capability id must use lower-case names separated by dots",
            ));
        }
        Ok(CapabilityId(value.to_owned()))
    }
}

fn valid_capability_id(value: &str) -> bool {
    !value.is_empty()
        && value.split('.').all(|segment| {
            let mut bytes = segment.bytes();
            matches!(bytes.next(), Some(byte) if byte.is_ascii_lowercase())
                && bytes
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        })
}

/// Names how a side effect may be retried after an interrupted call.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverySemantics {
    /// Requires a retry-stable key at the capability boundary.
    IdempotentWithKey,
    /// Delegates deduplication to the external connector.
    ConnectorDeduplicated,
    /// Allows the same stable effect identity to be executed again.
    AtLeastOnce,
    /// Treats an interrupted effect as ambiguous instead of retrying it.
    UnsafeToRetry,
}

/// Declares one capability available to an invocation.
/// One tool the model may call: its name, what it does, the shape of its
/// arguments, and what a retry means.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Capability {
    pub id: CapabilityId,
    pub description: String,
    pub input_schema: Map<String, Value>,
    #[serde(default)]
    pub delivery_semantics: Option<DeliverySemantics>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CapabilityInvocation {
    /// Identifies the canonical capability implementation.
    pub capability_id: CapabilityId,
    /// Carries validated canonical JSON arguments.
    pub params: Map<String, Value>,
    /// Scopes local execution when the invocation supplied a directory.
    pub base_directory: Option<String>,
    /// Carries a retry-stable side-effect identity when needed.
    pub effect_key: Option<String>,
    /// Identifies the journal event that recorded the call, when one did.
    pub event_id: Option<String>,
}

/// Executes validated capabilities without choosing a host or plugin system.
pub trait CapabilityExecutor {
    /// Executes one canonical invocation.
    fn execute<'a>(
        &'a mut self,
        invocation: &'a CapabilityInvocation,
        abort: &'a dyn AbortSignal,
    ) -> CapabilityFuture<'a>;
}

/// Persists complete journal drafts at the moment they become true.
pub trait DraftRecorder {
    /// Records one draft under its causal event identity before execution
    /// crosses its durability boundary.
    ///
    /// Returns the retained event identity. A durable sink can resolve an
    /// idempotency duplicate to an earlier event identity.
    fn record(&mut self, event_id: &str, draft: &DraftEvent) -> Result<String, AgentError>;

    /// Stores trace values before a durable draft refers to their addresses.
    ///
    /// The default keeps injected test recorders source-compatible.
    fn record_trace(&mut self, _trace: &TraceBatch) -> Result<(), AgentError> {
        Ok(())
    }
}

/// Supplies deterministic identities without reading process-global randomness.
pub trait IdSource {
    /// Returns one non-empty event identity.
    fn next_id(&mut self) -> Result<String, AgentError>;
}
