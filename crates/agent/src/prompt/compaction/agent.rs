//! Explicit agent-authored compaction (`AgentCompaction:v1`) and pin validation.
//!
//! Validates compact/restore/pin/unpin operations against a live prompt's
//! harness pins, agent pins, and tool-call/result pairing invariants before
//! emitting deterministic derived `compacted_context` objects.

use std::collections::{BTreeSet, HashMap, HashSet};

use ansi_substrate::Derivation;
use serde_json::{Map, Value, json};

use crate::error::AgentError;
use crate::trace::TraceBatch;

use super::super::values::object;
use super::super::{PromptComponent, insert_component};
use super::{
    AGENT_COMPACTION_PRODUCER, ContextCompaction, ContextPin, ContextState, ContextValidationError,
    MAX_COMPACTION_SUMMARY_BYTES, MAX_PIN_REASON_CHARS, PreparedCompaction, assistant_call_ids,
    component_match_key, is_harness_pinned, matching_agent_pin, resolve_pinned_object_ids,
    tool_result_call_id, validate_b3_object_id,
};

/// Validates a compaction request against the currently projected prompt and
/// constructs its deterministic derived `compacted_context` component and trace.
///
/// # Errors
///
/// Returns [`ContextValidationError`] when inputs are malformed, target missing
/// or pinned components, exceed summary size bounds, target an in-flight tool
/// call, or split an assistant tool-call / tool-result pair.
pub fn prepare_compaction(
    components: &[PromptComponent],
    state: &ContextState,
    target_ids: &[String],
    summary: &str,
) -> Result<PreparedCompaction, ContextValidationError> {
    if target_ids.is_empty() {
        return Err(ContextValidationError::invalid(
            "compact requires a non-empty list of component object_ids",
        ));
    }
    if summary.trim().is_empty() {
        return Err(ContextValidationError::invalid(
            "compact summary must be a non-empty string",
        ));
    }
    if summary.len() > MAX_COMPACTION_SUMMARY_BYTES {
        return Err(ContextValidationError::invalid(format!(
            "compact summary exceeds maximum size of {MAX_COMPACTION_SUMMARY_BYTES} bytes"
        )));
    }
    let mut seen = HashSet::with_capacity(target_ids.len());
    for id in target_ids {
        validate_b3_object_id(id)?;
        if !seen.insert(id.as_str()) {
            return Err(ContextValidationError::invalid(format!(
                "compact components list contains duplicate object_id {id}"
            )));
        }
    }

    let mut index_by_id: HashMap<&str, usize> = HashMap::with_capacity(components.len());
    for (index, component) in components.iter().enumerate() {
        if let Some(id) = component.object_id.as_deref() {
            index_by_id.insert(id, index);
        }
    }

    let mut missing = Vec::new();
    let mut target_indices = Vec::with_capacity(target_ids.len());
    for id in target_ids {
        match index_by_id.get(id.as_str()) {
            Some(&index) => target_indices.push(index),
            None => missing.push(id.as_str()),
        }
    }
    if !missing.is_empty() {
        return Err(ContextValidationError::invalid(format!(
            "compact target component(s) not present in current prompt: {}",
            missing.join(", ")
        )));
    }
    target_indices.sort_unstable();

    let pinned_ids = resolve_pinned_object_ids(components, state)?;
    for &index in &target_indices {
        let component = &components[index];
        let id = component.object_id.as_deref().unwrap_or("");
        if is_harness_pinned(component) {
            return Err(ContextValidationError::permission_denied(format!(
                "component {id} ({}) is harness-pinned and cannot be compacted",
                component.kind
            )));
        }
        if pinned_ids.contains(id) {
            return Err(ContextValidationError::invalid(format!(
                "component {id} is pinned by the agent; unpin it before compacting"
            )));
        }
    }

    let target_set: HashSet<usize> = target_indices.iter().copied().collect();
    let tool_call_id = validate_pair_integrity(components, &target_indices, &target_set)?;

    let mut replaced_object_ids = Vec::with_capacity(target_indices.len());
    let mut match_keys = Vec::with_capacity(target_indices.len());
    for &index in &target_indices {
        let component = &components[index];
        let id = component
            .object_id
            .clone()
            .ok_or_else(|| AgentError::trace("prompt component is missing its object_id"))?;
        replaced_object_ids.push(id);
        match_keys.push(component_match_key(component)?);
    }

    let mut component =
        build_compacted_component(&replaced_object_ids, summary, tool_call_id.as_deref());
    let mut trace = TraceBatch::default();
    let object_id = insert_component(&mut trace, &component)?;
    component.object_id = Some(object_id.clone());
    trace.insert_derivation(Derivation {
        producer: AGENT_COMPACTION_PRODUCER.to_owned(),
        output_id: object_id.clone(),
        input_ids: replaced_object_ids.clone(),
        params: Map::new(),
    })?;

    Ok(PreparedCompaction {
        compaction: ContextCompaction {
            object_id,
            replaced_object_ids,
            match_keys,
            summary: summary.to_owned(),
            tool_call_id,
        },
        component,
        trace,
    })
}

/// Validates restoring an active compaction by its derived `b3:...` `object_id`.
///
/// Refuses restoring a compaction whose derived `object_id` is currently
/// referenced as an input by a newer chained compaction, ensuring the
/// compaction DAG stays consistent.
///
/// # Errors
///
/// Returns [`ContextValidationError`] when `object_id` is invalid, not an
/// active compaction, or depended on by another active compaction.
pub fn validate_restore(
    state: &ContextState,
    object_id: &str,
) -> Result<ContextCompaction, ContextValidationError> {
    validate_b3_object_id(object_id)?;
    let Some(found) = state
        .compactions
        .iter()
        .find(|compaction| compaction.object_id == object_id)
    else {
        return Err(ContextValidationError::invalid(format!(
            "no active compaction with object_id {object_id}"
        )));
    };
    let dependents: Vec<&str> = state
        .compactions
        .iter()
        .filter(|other| {
            other.object_id != object_id
                && other
                    .replaced_object_ids
                    .iter()
                    .any(|replaced| replaced == object_id)
        })
        .map(|other| other.object_id.as_str())
        .collect();
    if !dependents.is_empty() {
        return Err(ContextValidationError::invalid(format!(
            "cannot restore {object_id} while chained compaction(s) depend on it: {}; restore dependent compaction(s) first",
            dependents.join(", ")
        )));
    }
    Ok(found.clone())
}

/// Validates an agent-authored pin request against the currently projected prompt.
///
/// # Errors
///
/// Returns [`ContextValidationError`] when `object_id` is malformed, absent
/// from the current prompt, already pinned by the harness, or `reason` exceeds
/// [`MAX_PIN_REASON_CHARS`].
pub fn validate_pin(
    components: &[PromptComponent],
    object_id: &str,
    reason: Option<&str>,
) -> Result<ContextPin, ContextValidationError> {
    validate_b3_object_id(object_id)?;
    let normalized_reason = match reason {
        Some(text) => {
            if text.chars().count() > MAX_PIN_REASON_CHARS {
                return Err(ContextValidationError::invalid(format!(
                    "pin reason exceeds maximum length of {MAX_PIN_REASON_CHARS} characters"
                )));
            }
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        None => None,
    };
    let Some(component) = components
        .iter()
        .find(|component| component.object_id.as_deref() == Some(object_id))
    else {
        return Err(ContextValidationError::invalid(format!(
            "component {object_id} is not present in the current prompt"
        )));
    };
    if is_harness_pinned(component) {
        return Err(ContextValidationError::permission_denied(format!(
            "component {object_id} ({}) is already pinned by the harness",
            component.kind
        )));
    }
    let match_key = Some(component_match_key(component)?);
    Ok(ContextPin {
        object_id: object_id.to_owned(),
        match_key,
        reason: normalized_reason,
    })
}

/// Validates removing an agent-authored pin, explicitly refusing harness pins.
///
/// # Errors
///
/// Returns [`ContextValidationError`] when `object_id` is malformed, names a
/// harness-pinned component, or is not currently pinned by the agent.
pub fn validate_unpin(
    components: &[PromptComponent],
    state: &ContextState,
    object_id: &str,
) -> Result<ContextPin, ContextValidationError> {
    validate_b3_object_id(object_id)?;
    if let Some(component) = components
        .iter()
        .find(|component| component.object_id.as_deref() == Some(object_id))
        && is_harness_pinned(component)
    {
        return Err(ContextValidationError::permission_denied(format!(
            "component {object_id} ({}) is harness-pinned and cannot be unpinned",
            component.kind
        )));
    }
    if let Some(pin) = state.pins.iter().find(|pin| pin.object_id == object_id) {
        return Ok(pin.clone());
    }
    if let Some(component) = components
        .iter()
        .find(|component| component.object_id.as_deref() == Some(object_id))
        && let Some(pin) = matching_agent_pin(component, state)?
    {
        return Ok(pin.clone());
    }
    Err(ContextValidationError::invalid(format!(
        "component {object_id} is not pinned by the agent"
    )))
}

/// Applies all active compactions in `compactions` to `components` in order,
/// inserting derived `compacted_context` objects and `AgentCompaction:v1`
/// derivations into `trace`.
pub(super) fn apply_agent_compactions(
    mut components: Vec<PromptComponent>,
    compactions: &[ContextCompaction],
    trace: &mut TraceBatch,
) -> Result<Vec<PromptComponent>, AgentError> {
    for compaction in compactions {
        let Some(matched_indices) = match_compaction_targets(&components, compaction)? else {
            continue;
        };
        let target_set: HashSet<usize> = matched_indices.iter().copied().collect();
        // Defensively skip if timeline slicing evicted part of an old compaction's
        // inputs and applying the partial match would split a tool exchange.
        if validate_pair_integrity(&components, &matched_indices, &target_set).is_err() {
            continue;
        }
        let mut compacted = build_compacted_component(
            &compaction.replaced_object_ids,
            &compaction.summary,
            compaction.tool_call_id.as_deref(),
        );
        let summary_object_id = insert_component(trace, &compacted)?;
        compacted.object_id = Some(summary_object_id.clone());
        trace.insert_derivation(Derivation {
            producer: AGENT_COMPACTION_PRODUCER.to_owned(),
            output_id: summary_object_id,
            input_ids: compaction.replaced_object_ids.clone(),
            params: Map::new(),
        })?;
        let first_index = matched_indices[0];
        let mut next = Vec::with_capacity(components.len() - matched_indices.len() + 1);
        for (index, component) in components.into_iter().enumerate() {
            if index == first_index {
                next.push(compacted.clone());
            } else if !target_set.contains(&index) {
                next.push(component);
            }
        }
        components = next;
    }
    Ok(components)
}

fn match_compaction_targets(
    components: &[PromptComponent],
    compaction: &ContextCompaction,
) -> Result<Option<Vec<usize>>, AgentError> {
    let mut used = HashSet::new();
    let mut matched = Vec::new();
    let mut match_keys_cache: Option<Vec<Option<String>>> = None;

    for (position, target_id) in compaction.replaced_object_ids.iter().enumerate() {
        let exact = components.iter().enumerate().find(|(index, component)| {
            !used.contains(index)
                && !is_harness_pinned(component)
                && component.object_id.as_deref() == Some(target_id.as_str())
        });
        if let Some((index, _component)) = exact {
            used.insert(index);
            matched.push(index);
            continue;
        }
        if let Some(expected_key) = compaction.match_keys.get(position) {
            let keys = match &match_keys_cache {
                Some(keys) => keys,
                None => {
                    let mut computed = Vec::with_capacity(components.len());
                    for component in components {
                        if is_harness_pinned(component) {
                            computed.push(None);
                        } else {
                            computed.push(Some(component_match_key(component)?));
                        }
                    }
                    match_keys_cache.insert(computed)
                }
            };
            if let Some((index, _key)) = keys.iter().enumerate().find(|(index, key)| {
                !used.contains(index) && key.as_deref() == Some(expected_key.as_str())
            }) {
                used.insert(index);
                matched.push(index);
            }
        }
    }
    if matched.is_empty() {
        return Ok(None);
    }
    matched.sort_unstable();
    Ok(Some(matched))
}

fn validate_pair_integrity(
    components: &[PromptComponent],
    target_indices: &[usize],
    target_set: &HashSet<usize>,
) -> Result<Option<String>, AgentError> {
    // Allow standalone compaction of a single completed `role: "tool"` result
    // by preserving its `role: "tool"` and `tool_call_id` in the summary message.
    if target_indices.len() == 1 {
        let component = &components[target_indices[0]];
        if let Some(call_id) = tool_result_call_id(component) {
            return Ok(Some(call_id.to_owned()));
        }
    }

    let mut assistant_for_call: HashMap<&str, usize> = HashMap::new();
    let mut results_for_call: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, component) in components.iter().enumerate() {
        for call_id in assistant_call_ids(component) {
            assistant_for_call.insert(call_id, index);
        }
        if let Some(call_id) = tool_result_call_id(component) {
            results_for_call.entry(call_id).or_default().push(index);
        }
    }

    let mut missing_paired_indices = BTreeSet::new();
    for &index in target_indices {
        let component = &components[index];
        let declared_calls = assistant_call_ids(component);
        if !declared_calls.is_empty() {
            let assistant_id = component.object_id.as_deref().unwrap_or("");
            for call_id in declared_calls {
                let Some(result_indices) = results_for_call.get(call_id) else {
                    return Err(AgentError::prompt(format!(
                        "cannot compact in-flight assistant tool-call component {assistant_id}: tool_call {call_id:?} has no completed tool_result"
                    )));
                };
                for &result_index in result_indices {
                    if !target_set.contains(&result_index) {
                        missing_paired_indices.insert(result_index);
                    }
                }
            }
        }
        if let Some(call_id) = tool_result_call_id(component)
            && let Some(&assistant_index) = assistant_for_call.get(call_id)
            && !target_set.contains(&assistant_index)
        {
            missing_paired_indices.insert(assistant_index);
        }
    }

    if !missing_paired_indices.is_empty() {
        let missing_ids: Vec<&str> = missing_paired_indices
            .into_iter()
            .filter_map(|index| components[index].object_id.as_deref())
            .collect();
        return Err(AgentError::prompt(format!(
            "compaction would break tool-call/result pairing; include missing paired component(s): {} (or compact a single tool_result on its own)",
            missing_ids.join(", ")
        )));
    }
    Ok(None)
}

fn build_compacted_component(
    replaced_object_ids: &[String],
    summary: &str,
    tool_call_id: Option<&str>,
) -> PromptComponent {
    let object_refs = replaced_object_ids
        .iter()
        .map(|id| format!("/context/objects/{id}"))
        .collect::<Vec<_>>()
        .join(", ");
    let rendered = format!(
        "[compacted {} items — inspect originals under {object_refs}]\n{summary}",
        replaced_object_ids.len()
    );
    let message = match tool_call_id {
        Some(call_id) => object(json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": rendered,
        })),
        None => object(json!({
            "role": "user",
            "content": rendered,
        })),
    };
    let mut data = object(json!({
        "method": "agent_compaction",
        "replaced_object_ids": replaced_object_ids,
        "summary": summary,
        "message": message,
    }));
    if let Some(call_id) = tool_call_id {
        data.insert(
            "source_kind".to_owned(),
            Value::String("tool_result".to_owned()),
        );
        data.insert("tool_call_id".to_owned(), Value::String(call_id.to_owned()));
    }
    let source_object_id = if replaced_object_ids.len() == 1 {
        Some(replaced_object_ids[0].clone())
    } else {
        None
    };
    PromptComponent {
        kind: "compacted_context".to_owned(),
        data,
        message: Some(message),
        representation: "summary".to_owned(),
        source_object_id,
        links: replaced_object_ids.to_vec(),
        object_id: None,
    }
}
