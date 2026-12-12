//! Shared session records without storage, provider, or configuration dependencies.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{fmt, path::PathBuf};
pub mod dispatch_types;
mod event;
pub mod event_types;
mod tools;
pub use event::*;
mod projection;
pub use projection::*;
pub use tools::*;
/// Identifies the layout served by the root and session directories.
pub const NAMESPACE_VERSION: &str = "ansi-namespace-v1";

pub const MODEL_CALL_LIMIT: &str = "The run reached its model-call limit before finishing.";
/// Identifies one canonical capability independently of its model-facing name.
///
/// # Examples
///
/// ```
/// let id: ansi_protocol::CapabilityId = "web_search".parse().unwrap();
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

/// Classifies a failure at the provider-neutral agent boundary.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentErrorKind {
    /// Rejects an invalid resolved invocation.
    Invocation,
    /// Rejects prompt data that cannot be rendered or addressed.
    Prompt,
    /// Reports a model-boundary failure.
    Model,
    /// Reports a capability-boundary failure.
    Tool,
    /// Reports an unavailable or invalid generated identity.
    Identity,
    /// Reports a trace value that cannot be encoded.
    Trace,
    /// Reports a failed immediate durable-draft recording.
    Durability,
}

/// Describes one non-abort agent failure.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct AgentError {
    /// Classifies the failing boundary.
    pub kind: AgentErrorKind,
    /// Explains the failure for a human reviewer.
    pub message: String,
}

impl AgentError {
    /// Creates an invocation validation error.
    pub fn invocation(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Invocation, message)
    }

    /// Creates a prompt construction error.
    pub fn prompt(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Prompt, message)
    }

    /// Creates a model-boundary error.
    pub fn model(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Model, message)
    }

    /// Creates a tool-boundary error.
    pub fn tool(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Tool, message)
    }

    /// Creates an identity-source error.
    pub fn identity(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Identity, message)
    }

    /// Creates a trace construction error.
    pub fn trace(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Trace, message)
    }

    /// Creates a durable-draft recording error.
    pub fn durability(message: impl Into<String>) -> Self {
        Self::new(AgentErrorKind::Durability, message)
    }

    fn new(kind: AgentErrorKind, message: impl Into<String>) -> Self {
        AgentError {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for AgentError {}

/// Provider-neutral token usage normalized across Chat Completions, Responses, and Anthropic.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct NormalizedUsage {
    /// Total prompt/input tokens (including cached reads and cache creation).
    #[serde(default)]
    pub input_tokens: u64,
    /// Output/completion tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// Total tokens (`input_tokens + output_tokens` when omitted by the provider).
    #[serde(default)]
    pub total_tokens: u64,
    /// Cached input tokens read from prompt cache.
    #[serde(default)]
    pub cached_input_tokens: u64,
    /// Cache creation input tokens (e.g. Anthropic prompt caching).
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    /// Reasoning tokens when reported separately by the provider.
    #[serde(default)]
    pub reasoning_tokens: u64,
}

impl NormalizedUsage {
    /// Extracts normalized token usage from any provider or journal usage JSON object.
    ///
    /// Returns `None` when the object contains none of the recognized token count fields.
    #[must_use]
    pub fn from_json(map: &Map<String, Value>) -> Option<Self> {
        let u64_field = |key: &str| map.get(key).and_then(Value::as_u64);
        let nested_u64 = |outer: &str, inner: &str| {
            map.get(outer)
                .and_then(Value::as_object)
                .and_then(|details| details.get(inner))
                .and_then(Value::as_u64)
        };
        let input = u64_field("input_tokens").or_else(|| u64_field("prompt_tokens"));
        let output = u64_field("output_tokens").or_else(|| u64_field("completion_tokens"));
        let total = u64_field("total_tokens");
        let cached = u64_field("cache_read_input_tokens")
            .or_else(|| u64_field("cached_input_tokens"))
            .or_else(|| u64_field("cached_tokens"))
            .or_else(|| nested_u64("input_tokens_details", "cached_tokens"))
            .or_else(|| nested_u64("prompt_tokens_details", "cached_tokens"));
        let cache_creation = u64_field("cache_creation_input_tokens");
        let reasoning = u64_field("reasoning_tokens")
            .or_else(|| nested_u64("output_tokens_details", "reasoning_tokens"))
            .or_else(|| nested_u64("completion_tokens_details", "reasoning_tokens"));

        if input.is_none()
            && output.is_none()
            && total.is_none()
            && cached.is_none()
            && cache_creation.is_none()
            && reasoning.is_none()
        {
            return None;
        }
        let input_tokens = input.unwrap_or(0);
        let output_tokens = output.unwrap_or(0);
        let total_tokens = total.unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
        Some(Self {
            input_tokens,
            output_tokens,
            total_tokens,
            cached_input_tokens: cached.unwrap_or(0),
            cache_creation_input_tokens: cache_creation.unwrap_or(0),
            reasoning_tokens: reasoning.unwrap_or(0),
        })
    }

    /// Serializes normalized usage into the canonical telemetry JSON object shape.
    #[must_use]
    pub fn to_wire_map(self) -> Map<String, Value> {
        let mut usage = Map::from_iter([
            ("prompt_tokens".to_owned(), json!(self.input_tokens)),
            ("completion_tokens".to_owned(), json!(self.output_tokens)),
            ("total_tokens".to_owned(), json!(self.total_tokens)),
        ]);
        if self.cache_creation_input_tokens > 0 {
            usage.insert(
                "cache_creation_input_tokens".to_owned(),
                json!(self.cache_creation_input_tokens),
            );
        }
        if self.cached_input_tokens > 0 {
            usage.insert(
                "cache_read_input_tokens".to_owned(),
                json!(self.cached_input_tokens),
            );
        }
        if self.reasoning_tokens > 0 {
            usage.insert("reasoning_tokens".to_owned(), json!(self.reasoning_tokens));
        }
        usage
    }
}

/// Reports transient output without turning it into a durable event proposal.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Observation {
    /// Carries one streamed answer fragment.
    TextDelta { text: String },
    /// Carries one streamed reasoning fragment.
    ReasoningDelta { text: String },
    /// Carries a transient run status.
    Status { status: String, text: String },
    /// Reports that one tool call was accepted and is about to run.
    ToolCallStarted {
        /// Names the tool as the model called it.
        name: String,
        /// Identifies the canonical capability the name resolved to, absent
        /// when the call named no known tool.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capability_id: Option<CapabilityId>,
        /// Carries the parsed arguments.
        input: Map<String, Value>,
    },
    /// Reports that one tool call returned.
    ToolCallFinished {
        /// Names the tool as the model called it.
        name: String,
        /// Identifies the canonical capability that ran, absent when the
        /// call was rejected before any capability ran.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capability_id: Option<CapabilityId>,
        /// Carries the tool's status word.
        status: String,
        /// Carries the tool's result object.
        result: Map<String, Value>,
    },
}

/// Reports one transient observation from an active agent run.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct AgentProgress {
    /// Durable queue item that owns this run.
    pub queue_item_id: String,
    /// Active agent slug.
    pub agent_slug: String,
    /// Resolved durable session.
    pub session_id: String,
    /// Active invocation run.
    pub run_id: String,
    /// Transient model observation.
    pub observation: Observation,
}

/// A frontend's page of journal events in one session, excluding after and including through.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ObservationWindow {
    /// The exact session ID.
    pub session: String,
    /// The client whose own runs will be suppressed.
    pub frontend: String,
    /// Last acknowledged cursor.
    pub after: u64,
    /// Last cursor delivered on this page.
    pub through: u64,
}

/// Turn numbers and ownership needed to render one observed page.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ObservationContext {
    /// One beyond the number of queued inputs in the whole session.
    pub next_turn: u64,
    /// One-based queue positions keyed by input event ID.
    pub numbers: std::collections::BTreeMap<String, usize>,
    /// Requested and attempted run IDs belonging to the observing frontend.
    pub own_runs: std::collections::BTreeSet<String>,
}

/// One session as the index lists it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SessionIndexEntry {
    /// The session's id.
    pub id: String,
    /// The name it goes by, when it has one.
    #[serde(default)]
    pub name: Option<String>,
    /// The agent of its first turn; empty for a shell that only bound itself.
    #[serde(default)]
    pub agent: String,
    /// The revision its first turn pinned.
    #[serde(default)]
    pub revision_id: Option<String>,
    /// The first turn's input; none for a session without a turn.
    #[serde(default)]
    pub preview: Option<String>,
    /// How many turns it has.
    #[serde(default)]
    pub turns: usize,
    /// The cursor of its newest activity, naming aside; zero for none.
    #[serde(default)]
    pub latest_cursor: u64,
    /// Its workspace: the pinned revision's project root, or the shell's
    /// binding; none when the revision cannot be found.
    #[serde(default)]
    pub workspace: Option<PathBuf>,
}

/// What a session selector names among a set of sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    /// Exactly one session.
    Unique(String),
    /// More than one session, none of them by its exact id.
    Ambiguous,
    /// No session.
    None,
}

/// Resolves a selector the one way every lookup does: surrounding space is
/// ignored, an exact id wins, then a session's exact name, then an id prefix.
/// A name or prefix that fits more than one session is ambiguous, and an
/// empty selector names nothing.
pub fn select_session<'a>(
    sessions: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    selector: &str,
) -> Selection {
    let selector = selector.trim();
    if selector.is_empty() {
        return Selection::None;
    }
    let mut named = Vec::new();
    let mut prefixed = Vec::new();
    for (id, name) in sessions {
        if id == selector {
            return Selection::Unique(id.to_owned());
        }
        if name == Some(selector) {
            named.push(id);
        }
        if id.starts_with(selector) {
            prefixed.push(id);
        }
    }
    let mut matches = if named.is_empty() { prefixed } else { named };
    matches.dedup();
    match matches.as_slice() {
        [id] => Selection::Unique((*id).to_owned()),
        [] => Selection::None,
        _several => Selection::Ambiguous,
    }
}

#[cfg(test)]
mod tests {
    use crate::{Selection, select_session};

    const SESSIONS: [(&str, Option<&str>); 3] = [
        ("session-abc", Some("tests")),
        ("session-abd", None),
        ("session-xyz", Some("session-ab")),
    ];

    #[test]
    fn select_session_resolves_precedence_ambiguity_and_misses() {
        assert_eq!(
            select_session(SESSIONS, " session-abd "),
            Selection::Unique("session-abd".into())
        );
        assert_eq!(
            select_session(SESSIONS, "session-ab"),
            Selection::Unique("session-xyz".into())
        );
        assert_eq!(
            select_session(SESSIONS, "session-x"),
            Selection::Unique("session-xyz".into())
        );
        assert_eq!(select_session(SESSIONS, "session-a"), Selection::Ambiguous);
        assert_eq!(select_session(SESSIONS, "other"), Selection::None);
        assert_eq!(select_session(SESSIONS, "  "), Selection::None);
    }
}
