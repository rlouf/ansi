//! Unified prompt compaction stage: agent-authored compactions, pin protection,
//! deterministic fallback transforms, and shared tool-pair/token invariants.
//!
//! Keeping both explicit agent compactions (`AgentCompaction:v1`) and automatic
//! fallbacks (`PromptStructuralTrim:v1`, `DropOldest`) under one module ensures
//! they share one definition of harness/agent pins, tool-call/result pairing,
//! and token estimation while keeping `build_prompt` to a single compaction
//! phase after initial component addressing.

use std::collections::HashSet;
use std::fmt;

use ansi_substrate::{Derivation, canonical_json};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::AgentError;
use crate::trace::TraceBatch;

use super::values::compact_json;
use super::{PromptComponent, insert_component};

mod agent;
mod automatic;
#[cfg(test)]
mod tests;

pub use agent::{prepare_compaction, validate_pin, validate_restore, validate_unpin};

/// Classifies why a context-overlay mutation was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextErrorKind {
    /// Malformed arguments, missing target, bounds exceeded, or pair-integrity violation.
    InvalidInput,
    /// Refused because the target is protected by a harness pin.
    PermissionDenied,
}

/// Structured validation error returned by context-overlay validators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextValidationError {
    /// Category used by transport boundaries to choose the right error code.
    pub kind: ContextErrorKind,
    /// Human-readable refusal reason.
    pub message: String,
}

impl ContextValidationError {
    pub(self) fn invalid(message: impl Into<String>) -> Self {
        Self {
            kind: ContextErrorKind::InvalidInput,
            message: message.into(),
        }
    }

    pub(self) fn permission_denied(message: impl Into<String>) -> Self {
        Self {
            kind: ContextErrorKind::PermissionDenied,
            message: message.into(),
        }
    }
}

impl fmt::Display for ContextValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ContextValidationError {}

impl From<AgentError> for ContextValidationError {
    fn from(error: AgentError) -> Self {
        Self::invalid(error.message)
    }
}

/// Producer name recorded on substrate derivations for agent-authored compactions.
pub const AGENT_COMPACTION_PRODUCER: &str = "AgentCompaction:v1";
/// Maximum UTF-8 byte length accepted for one compaction summary.
pub const MAX_COMPACTION_SUMMARY_BYTES: usize = 16 * 1024;
/// Maximum Unicode scalar count accepted for an agent-authored pin reason.
pub const MAX_PIN_REASON_CHARS: usize = 512;

const DEFAULT_STRUCTURAL_TRIM_CHARS: usize = 120_000;

/// Selects one deterministic fallback prompt compaction strategy.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptTransform {
    /// Preserves every projected component.
    #[default]
    None,
    /// Replaces large historical tool results with trace-linked stubs.
    StructuralTrim {
        /// Trims content whose character count exceeds this boundary.
        #[serde(default = "default_structural_trim_chars")]
        max_content_chars: usize,
    },
    /// Removes the oldest unpinned historical exchanges until the estimate fits.
    DropOldest {
        /// Bounds the deterministic approximate input-token count.
        max_tokens: usize,
    },
}

fn default_structural_trim_chars() -> usize {
    DEFAULT_STRUCTURAL_TRIM_CHARS
}

/// Describes why the harness retains one required prompt component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessPinInfo {
    /// Authority tier (`"system"`, `"tool_definition"`, `"user"`, or `"reference"`).
    pub authority: &'static str,
    /// Human-readable reason the harness retains this component.
    pub reason: &'static str,
}

/// One active agent-authored compaction, identified by its derived `b3:...` address.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ContextCompaction {
    /// Content address (`b3:...`) of the derived `compacted_context` component.
    pub object_id: String,
    /// Replaced `b3:...` component object IDs in prompt order at compaction time.
    pub replaced_object_ids: Vec<String>,
    /// Agent-authored summary text.
    pub summary: String,
    /// Preserved `tool_call_id` when replacing a single standalone `role: "tool"` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// One active agent-authored pin protecting a component from automatic transforms.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ContextPin {
    /// Stable component `b3:...` object ID as pinned.
    pub object_id: String,
    /// Optional short reason supplied by the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Durable agent-authored context overlay applied during prompt construction.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct ContextState {
    /// Active compactions in application order.
    #[serde(default)]
    pub compactions: Vec<ContextCompaction>,
    /// Active agent-authored pins.
    #[serde(default)]
    pub pins: Vec<ContextPin>,
}

impl ContextState {
    /// Reports whether no agent-authored compactions or pins are active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.compactions.is_empty() && self.pins.is_empty()
    }
}

/// Supplies the latest session context overlay before each model prompt build.
pub trait ContextStateProvider {
    /// Returns the session's active compactions and agent-authored pins.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the context overlay cannot be loaded.
    fn context_state(&mut self) -> Result<ContextState, AgentError>;
}

/// Validated compaction artifact ready for durable journal and substrate recording.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedCompaction {
    /// Durable compaction record to append to `ContextState`.
    pub compaction: ContextCompaction,
    /// Addressed `compacted_context` prompt component.
    pub component: PromptComponent,
    /// Trace object and `AgentCompaction:v1` derivation for substrate persistence.
    pub trace: TraceBatch,
}

/// Runs the full compaction pipeline over addressed components: explicit agent
/// compactions first, then the configured automatic fallback transform while
/// honoring all harness and agent pins.
pub(super) fn apply(
    components: Vec<PromptComponent>,
    context_state: &ContextState,
    transform: &PromptTransform,
    trace: &mut TraceBatch,
) -> Result<Vec<PromptComponent>, AgentError> {
    let components = agent::apply_agent_compactions(components, &context_state.compactions, trace)?;
    let pinned_ids = resolve_pinned_object_ids(&components, context_state);
    let producer = automatic::transform_producer(transform);
    let mut components = automatic::apply_automatic_transform(components, transform, &pinned_ids)?;
    for component in &mut components {
        if component.object_id.is_some() {
            continue;
        }
        let object_id = insert_component(trace, component)?;
        component.object_id = Some(object_id.clone());
        if let Some(producer) = producer
            && !component.links.is_empty()
        {
            trace.insert_derivation(Derivation {
                producer: producer.to_owned(),
                output_id: object_id,
                input_ids: component.links.clone(),
                params: Map::new(),
            })?;
        }
    }
    Ok(components)
}

/// Returns the harness pin metadata for a component required by the runtime, or `None`.
#[must_use]
pub fn harness_pin_info(component: &PromptComponent) -> Option<HarnessPinInfo> {
    if component.kind == "system_prompt" {
        Some(HarnessPinInfo {
            authority: "system",
            reason: "Harness and agent instructions included on every call",
        })
    } else if component.kind == "tool_descriptor_set" {
        Some(HarnessPinInfo {
            authority: "tool_definition",
            reason: "Available action interfaces included on every call",
        })
    } else if component.kind == "user_message" && component.data.contains_key("objective") {
        Some(HarnessPinInfo {
            authority: "user",
            reason: "Current request retained throughout this turn",
        })
    } else if component.kind == "project_context" {
        Some(HarnessPinInfo {
            authority: "reference",
            reason: "Caller context included with the current request",
        })
    } else {
        None
    }
}

/// Reports whether `component` is pinned by the harness and therefore inviolable.
#[must_use]
pub fn is_harness_pinned(component: &PromptComponent) -> bool {
    harness_pin_info(component).is_some()
}

/// Validates that `id` is a well-formed `substrate-v0` BLAKE3 content address (`b3:` + 64 lowercase hex chars).
///
/// # Errors
///
/// Returns [`AgentError`] when `id` is not a valid `b3:...` object address.
pub fn validate_b3_object_id(id: &str) -> Result<(), AgentError> {
    let Some(hex) = id.strip_prefix("b3:") else {
        return Err(AgentError::prompt(format!(
            "invalid object_id {id:?}: expected b3:<64 lowercase hex characters>"
        )));
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(AgentError::prompt(format!(
            "invalid object_id {id:?}: expected b3:<64 lowercase hex characters>"
        )));
    }
    Ok(())
}

/// Resolves every component `object_id` in `components` protected by either a
/// harness pin or an active agent-authored pin.
#[must_use]
pub fn resolve_pinned_object_ids(
    components: &[PromptComponent],
    state: &ContextState,
) -> HashSet<String> {
    let mut pinned = HashSet::new();
    let agent_ids: HashSet<&str> = state
        .pins
        .iter()
        .map(|pin| pin.object_id.as_str())
        .collect();
    for component in components {
        let Some(object_id) = component.object_id.as_deref() else {
            continue;
        };
        if is_harness_pinned(component) || agent_ids.contains(object_id) {
            pinned.insert(object_id.to_owned());
        }
    }
    pinned
}

/// Finds the active agent pin matching `component`, if any.
#[must_use]
pub fn matching_agent_pin<'a>(
    component: &PromptComponent,
    state: &'a ContextState,
) -> Option<&'a ContextPin> {
    let object_id = component.object_id.as_deref()?;
    state.pins.iter().find(|pin| pin.object_id == object_id)
}

/// Estimates the approximate token cost of one prompt component deterministically.
///
/// # Errors
///
/// Returns [`AgentError`] when the component cannot be canonically encoded.
pub fn estimated_component_tokens(component: &PromptComponent) -> Result<usize, AgentError> {
    let char_count = if let Some(message) = &component.message {
        match message.get("content").and_then(Value::as_str) {
            Some(content) => {
                let mut count = content.chars().count();
                if let Some(tool_calls) = message.get("tool_calls") {
                    count = count.saturating_add(compact_json(tool_calls)?.chars().count());
                }
                if let Some(thinking_blocks) =
                    message.get("_anthropic_thinking").and_then(Value::as_array)
                {
                    for block in thinking_blocks {
                        if let Some(thinking) = block.get("thinking").and_then(Value::as_str) {
                            count = count.saturating_add(thinking.chars().count());
                        } else if let Some(data) = block.get("data").and_then(Value::as_str) {
                            count = count.saturating_add(data.chars().count());
                        }
                    }
                }
                count
            }
            None => compact_json(&Value::Object(message.clone()))?
                .chars()
                .count(),
        }
    } else {
        let bytes = canonical_json(&Value::Object(component.data.clone()))
            .map_err(|error| AgentError::prompt(error.to_string()))?;
        String::from_utf8(bytes)
            .map_err(|error| AgentError::prompt(error.to_string()))?
            .chars()
            .count()
    };
    if char_count == 0 {
        return Ok(0);
    }
    Ok(char_count.div_ceil(4).max(1))
}

fn estimated_prompt_tokens(components: &[PromptComponent]) -> Result<usize, AgentError> {
    let mut total = 0;
    for component in components {
        total += estimated_component_tokens(component)?;
    }
    Ok(total)
}

fn is_pinned(component: &PromptComponent, pinned_ids: &HashSet<String>) -> bool {
    if is_harness_pinned(component) {
        return true;
    }
    component
        .object_id
        .as_deref()
        .is_some_and(|id| pinned_ids.contains(id))
}

fn assistant_call_ids(component: &PromptComponent) -> Vec<&str> {
    let Some(message) = &component.message else {
        return Vec::new();
    };
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return Vec::new();
    }
    let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    calls
        .iter()
        .filter_map(|call| call.get("id").and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .collect()
}

fn tool_result_call_id(component: &PromptComponent) -> Option<&str> {
    let message = component.message.as_ref()?;
    if message.get("role").and_then(Value::as_str) != Some("tool") {
        return None;
    }
    message
        .get("tool_call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn is_result_for_calls(component: &PromptComponent, call_ids: &HashSet<&str>) -> bool {
    if call_ids.is_empty() {
        return false;
    }
    tool_result_call_id(component).is_some_and(|call_id| call_ids.contains(call_id))
}
