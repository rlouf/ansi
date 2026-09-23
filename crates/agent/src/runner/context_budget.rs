//! Answers the context-budget control tool from the run's own telemetry,
//! so the model can see how close it is to its window.

use ansi_substrate::canonical_json;
use serde_json::{Map, Value, json};

use crate::error::AgentError;
use crate::invocation::AgentInvocation;
use crate::prompt::PromptTransform;
use crate::result::AgentRunResult;

use super::values::object;

pub(super) fn context_budget_result(
    invocation: &AgentInvocation,
    result: &AgentRunResult,
) -> Result<Map<String, Value>, AgentError> {
    let prompt_tokens = provider_prompt_tokens(&result.telemetry)
        .map(|tokens| (tokens, "provider"))
        .or_else(|| estimated_latest_prompt_tokens(result).map(|tokens| (tokens, "estimate")));
    let context_window_tokens = result
        .telemetry
        .get("model_context_tokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0);
    let reserved_output_tokens = invocation.max_tokens;
    let remaining_tokens = match (context_window_tokens, prompt_tokens) {
        (Some(context), Some((prompt, _source))) => {
            Some(i128::from(context) - i128::from(prompt) - i128::from(reserved_output_tokens))
        }
        (None, _) | (_, None) => None,
    };
    let usage_ratio = match (context_window_tokens, prompt_tokens) {
        (Some(context), Some((prompt, _source))) if context > reserved_output_tokens => {
            Some(prompt as f64 / (context - reserved_output_tokens) as f64)
        }
        (Some(_), Some((_, _))) | (None, _) | (_, None) => None,
    };
    let (compaction_strategy, default_threshold) = match &invocation.prompt_transform {
        PromptTransform::None => ("off", None),
        PromptTransform::StructuralTrim { .. } => ("structural_trim", None),
        PromptTransform::DropOldest { max_tokens } => ("drop_oldest", Some(*max_tokens)),
    };
    let compaction_threshold_tokens = invocation.compaction_threshold_tokens.or(default_threshold);
    Ok(object(json!({
        "ok": true,
        "context_window_tokens": context_window_tokens,
        "prompt_tokens": prompt_tokens.map(|(tokens, _source)| tokens),
        "prompt_tokens_source": prompt_tokens
            .map(|(_tokens, source)| source)
            .unwrap_or("unavailable"),
        "reserved_output_tokens": reserved_output_tokens,
        "remaining_tokens": remaining_tokens,
        "usage_ratio": usage_ratio,
        "compaction_strategy": compaction_strategy,
        "compaction_threshold_tokens": compaction_threshold_tokens,
    })))
}

fn provider_prompt_tokens(telemetry: &Map<String, Value>) -> Option<u64> {
    let values = telemetry
        .get("usage")
        .and_then(Value::as_object)
        .unwrap_or(telemetry);
    values
        .get("prompt_tokens")
        .or_else(|| values.get("input_tokens"))
        .and_then(Value::as_u64)
}

fn estimated_latest_prompt_tokens(result: &AgentRunResult) -> Option<u64> {
    let prompt_id = &result.prompt_traces.last()?.prompt_object_id;
    let prompt = result
        .trace
        .objects
        .iter()
        .find(|row| row.id == *prompt_id)?;
    let mut tokens = 0_u64;
    for link in &prompt.object.links {
        let Some(component) = result.trace.objects.iter().find(|row| row.id == *link) else {
            continue;
        };
        let bytes = canonical_json(&Value::Object(component.object.data.clone())).ok()?;
        let text = String::from_utf8(bytes).ok()?;
        if !text.is_empty() {
            tokens += text.chars().count().div_ceil(4).max(1) as u64;
        }
    }
    Some(tokens)
}
