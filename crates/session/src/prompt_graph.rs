//! Prompt Merkle DAG projection, step-to-step prefix diffs, and offline counterfactual recompilation.

use std::time::Instant;

use ansi_dispatch::DispatchError;
use ansi_substrate::{Derivation, Object, canonical_json, hash_bytes};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::projection::Projection;

const MODEL_CALL_EVENT: &str = "ansi.model_call.completed";
const PROMPT_BUILDER_PRODUCER: &str = "PromptBuilder";
const RUNTIME_SECTION_MARKERS: [&str; 3] = [
    "\n\nSkills available under /skills;",
    "\n\nTools available under /tools;",
    "\n\nRuntime: ANSI Plan 9 OS",
];

/// One addressed prompt component inside a recorded model call.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptComponentRef {
    /// Content address (`b3:...`) of this component object.
    pub object_id: String,
    /// Domain kind (`system_prompt`, `tool_descriptor_set`, `user_message`, ...).
    pub kind: String,
    /// Full immutable substrate object.
    pub object: Object,
}

/// One model-call step inside a turn's prompt Merkle DAG.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptStep {
    /// 1-based model-call index within the turn.
    pub step: usize,
    /// Journal cursor of the `ansi.model_call.completed` event, when present.
    pub cursor: Option<u64>,
    /// Content address (`b3:...`) of the `prompt` root object.
    pub prompt_object_id: String,
    /// Content address (`b3:...`) of the canonical wire request payload.
    pub payload_address: String,
    /// Ordered prompt components linked by the `prompt` root object.
    pub components: Vec<PromptComponentRef>,
    /// `PromptBuilder` derivation binding component inputs and parameters to the root.
    pub derivation: Option<Derivation>,
}

/// All recorded prompt steps for one turn.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptGraph {
    /// 1-based turn number within the session.
    pub turn: u64,
    /// Ordered model-call steps for this turn.
    pub steps: Vec<PromptStep>,
}

/// Classification of one aligned component row in a prompt diff.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffRowStatus {
    /// Prefix matches byte-for-byte up to and including this index.
    CacheHitPrefix,
    /// Appended leaf component after an intact prefix.
    NewLeaf,
    /// First component index where the hash diverged from the baseline.
    PrefixInvalidated,
    /// Component after an earlier prefix break (cannot reuse KV cache).
    InvalidatedDownstream,
    /// Component present in the baseline that was dropped in the comparison step.
    Removed,
}

/// One aligned row comparing two prompt component arrays at `index`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PromptDiffRow {
    /// 0-based position in `component_object_ids`.
    pub index: usize,
    /// Component `kind` at this index.
    pub kind: String,
    /// Component `b3:` address on the baseline side.
    pub left_id: Option<String>,
    /// Component `b3:` address on the comparison side.
    pub right_id: Option<String>,
    /// KV-cache prefix status at this index.
    pub status: DiffRowStatus,
}

/// Prefix comparison between two recorded steps of a turn.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StepDiff {
    /// 1-based step index of the baseline prompt.
    pub left_step: usize,
    /// `prompt_object_id` of the baseline prompt.
    pub left_prompt_id: String,
    /// 1-based step index of the compared prompt.
    pub right_step: usize,
    /// `prompt_object_id` of the compared prompt.
    pub right_prompt_id: String,
    /// Aligned component comparison rows.
    pub rows: Vec<PromptDiffRow>,
    /// Number of leading components that matched before any divergence.
    pub shared_prefix_len: usize,
    /// Total components in the baseline prompt.
    pub left_total: usize,
    /// First diverging `(index, kind)`, when the prefix did not hold across `left_total`.
    pub invalidated_at: Option<(usize, String)>,
}

/// Offline counterfactual recompilation result for one recorded step.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct OfflineRecompileDiff {
    /// 1-based step index that was recompiled.
    pub step: usize,
    /// Recorded `prompt_object_id`.
    pub recorded_prompt_id: String,
    /// Recompiled `prompt_object_id`.
    pub recompiled_prompt_id: String,
    /// Recorded `payload_address`.
    pub recorded_payload_address: String,
    /// Recompiled `payload_address`.
    pub recompiled_payload_address: String,
    /// Measured offline recompilation duration in microseconds.
    pub elapsed_micros: u64,
    /// Aligned component comparison rows.
    pub rows: Vec<PromptDiffRow>,
    /// Number of leading components that matched before any divergence.
    pub shared_prefix_len: usize,
    /// First diverging `(index, kind)`, when any component changed.
    pub invalidated_at: Option<(usize, String)>,
}

impl Projection<'_> {
    /// Rebuilds the ordered prompt Merkle DAG for every model call in `turn`.
    ///
    /// Returns `Ok(None)` when the turn does not exist or has no recorded model calls.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the journal or trace store cannot be read.
    pub fn prompt_graph(
        &self,
        session: &str,
        number: u64,
    ) -> Result<Option<PromptGraph>, DispatchError> {
        let Some(item) = self.turn(session, number)? else {
            return Ok(None);
        };
        let Some(run) = self.turn_run(&item)? else {
            return Ok(None);
        };
        let mut steps = Vec::new();
        for event in self.run_events(&run)? {
            if event.event_type != MODEL_CALL_EVENT {
                continue;
            }
            let Some(prompt_object_id) = event
                .payload
                .get("prompt_object_id")
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(prompt) = self.journal().trace_object(prompt_object_id)? else {
                continue;
            };
            let payload_address = prompt
                .data
                .get("payload_address")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let mut components = Vec::with_capacity(prompt.links.len());
            for link in &prompt.links {
                if let Some(component) = self.journal().trace_object(link)? {
                    components.push(PromptComponentRef {
                        object_id: link.clone(),
                        kind: component.kind.clone(),
                        object: component,
                    });
                }
            }
            let derivation = self
                .journal()
                .trace_derivations_for_output(prompt_object_id)?
                .into_iter()
                .find(|d| d.producer == PROMPT_BUILDER_PRODUCER);
            steps.push(PromptStep {
                step: steps.len() + 1,
                cursor: event.cursor,
                prompt_object_id: prompt_object_id.to_owned(),
                payload_address,
                components,
                derivation,
            });
        }
        if steps.is_empty() {
            return Ok(None);
        }
        Ok(Some(PromptGraph {
            turn: number,
            steps,
        }))
    }
}

/// Compares two recorded prompt steps component by component to verify KV-cache prefix stability.
#[must_use]
pub fn diff_prompt_steps(left: &PromptStep, right: &PromptStep) -> StepDiff {
    let left_pairs: Vec<(&str, &str)> = left
        .components
        .iter()
        .map(|c| (c.object_id.as_str(), c.kind.as_str()))
        .collect();
    let right_pairs: Vec<(&str, &str)> = right
        .components
        .iter()
        .map(|c| (c.object_id.as_str(), c.kind.as_str()))
        .collect();
    let (rows, shared_prefix_len, invalidated_at) = align_component_diff(&left_pairs, &right_pairs);
    StepDiff {
        left_step: left.step,
        left_prompt_id: left.prompt_object_id.clone(),
        right_step: right.step,
        right_prompt_id: right.prompt_object_id.clone(),
        rows,
        shared_prefix_len,
        left_total: left.components.len(),
        invalidated_at,
    }
}

/// Recompiles one recorded prompt step offline with replacement instructions,
/// hashing every modified object with canonical BLAKE3 (`Domain::Object`).
///
/// If `instructions` starts with YAML frontmatter (`---\n...\n---`), only the
/// Markdown body is used, matching `AGENT.md` agent files.
///
/// # Errors
///
/// Returns an error string if canonical JSON serialization or hashing fails.
pub fn recompile_step_with_instructions(
    step: &PromptStep,
    instructions: &str,
) -> Result<OfflineRecompileDiff, String> {
    let body = strip_frontmatter(instructions).trim();
    let started = Instant::now();

    let mut recompiled_components: Vec<(String, String, Object)> =
        Vec::with_capacity(step.components.len());
    for component in &step.components {
        if component.kind == "system_prompt" {
            let updated = rewrite_system_prompt(&component.object, body);
            let new_id = updated
                .content_address()
                .map_err(|error| format!("could not address recompiled system_prompt: {error}"))?
                .to_string();
            recompiled_components.push((new_id, updated.kind.clone(), updated));
        } else {
            recompiled_components.push((
                component.object_id.clone(),
                component.kind.clone(),
                component.object.clone(),
            ));
        }
    }

    let params = step
        .derivation
        .as_ref()
        .map(|derivation| &derivation.params);
    let payload_address = recompiled_payload_address(&recompiled_components, params)?;
    let links: Vec<String> = recompiled_components
        .iter()
        .map(|(id, _, _)| id.clone())
        .collect();
    let mut prompt_data = Map::new();
    prompt_data.insert(
        "payload_address".to_owned(),
        Value::String(payload_address.clone()),
    );
    let prompt_object = Object {
        kind: "prompt".to_owned(),
        schema: "ansi.prompt.v2".to_owned(),
        data: prompt_data,
        links,
    };
    let recompiled_prompt_id = prompt_object
        .content_address()
        .map_err(|error| format!("could not address recompiled prompt: {error}"))?
        .to_string();
    let elapsed_micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);

    let left_pairs: Vec<(&str, &str)> = step
        .components
        .iter()
        .map(|c| (c.object_id.as_str(), c.kind.as_str()))
        .collect();
    let right_pairs: Vec<(&str, &str)> = recompiled_components
        .iter()
        .map(|(id, kind, _)| (id.as_str(), kind.as_str()))
        .collect();
    let (rows, shared_prefix_len, invalidated_at) = align_component_diff(&left_pairs, &right_pairs);

    Ok(OfflineRecompileDiff {
        step: step.step,
        recorded_prompt_id: step.prompt_object_id.clone(),
        recompiled_prompt_id,
        recorded_payload_address: step.payload_address.clone(),
        recompiled_payload_address: payload_address,
        elapsed_micros,
        rows,
        shared_prefix_len,
        invalidated_at,
    })
}

fn align_component_diff(
    left: &[(&str, &str)],
    right: &[(&str, &str)],
) -> (Vec<PromptDiffRow>, usize, Option<(usize, String)>) {
    let total = left.len().max(right.len());
    let mut rows = Vec::with_capacity(total);
    let mut shared_prefix_len = 0;
    let mut invalidated_at: Option<(usize, String)> = None;

    for index in 0..total {
        match (left.get(index), right.get(index)) {
            (Some(&(left_id, left_kind)), Some(&(right_id, right_kind))) => {
                let status = if invalidated_at.is_some() {
                    DiffRowStatus::InvalidatedDownstream
                } else if left_id == right_id {
                    shared_prefix_len += 1;
                    DiffRowStatus::CacheHitPrefix
                } else {
                    invalidated_at = Some((index, right_kind.to_owned()));
                    DiffRowStatus::PrefixInvalidated
                };
                rows.push(PromptDiffRow {
                    index,
                    kind: if right_kind.is_empty() {
                        left_kind.to_owned()
                    } else {
                        right_kind.to_owned()
                    },
                    left_id: Some(left_id.to_owned()),
                    right_id: Some(right_id.to_owned()),
                    status,
                });
            }
            (None, Some(&(right_id, right_kind))) => {
                let status = if invalidated_at.is_some() {
                    DiffRowStatus::InvalidatedDownstream
                } else {
                    DiffRowStatus::NewLeaf
                };
                rows.push(PromptDiffRow {
                    index,
                    kind: right_kind.to_owned(),
                    left_id: None,
                    right_id: Some(right_id.to_owned()),
                    status,
                });
            }
            (Some(&(left_id, left_kind)), None) => {
                if invalidated_at.is_none() {
                    invalidated_at = Some((index, left_kind.to_owned()));
                }
                rows.push(PromptDiffRow {
                    index,
                    kind: left_kind.to_owned(),
                    left_id: Some(left_id.to_owned()),
                    right_id: None,
                    status: DiffRowStatus::Removed,
                });
            }
            (None, None) => {}
        }
    }
    (rows, shared_prefix_len, invalidated_at)
}

fn strip_frontmatter(text: &str) -> &str {
    let trimmed = text.trim_start_matches('\u{feff}');
    let Some(after_open) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return trimmed;
    };
    let mut offset = 0;
    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        offset += line.len();
        if stripped == "---" {
            return &after_open[offset..];
        }
    }
    trimmed
}

fn instruction_prefix_end(base_prompt: &str) -> usize {
    RUNTIME_SECTION_MARKERS
        .iter()
        .filter_map(|marker| base_prompt.find(marker))
        .min()
        .unwrap_or(base_prompt.len())
}

fn rewrite_system_prompt(original: &Object, new_instructions: &str) -> Object {
    let mut updated = original.clone();
    let Some(old_base) = original
        .data
        .get("base_prompt")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
    else {
        return updated;
    };
    let split = instruction_prefix_end(&old_base);
    let old_prefix = &old_base[..split];
    let new_base = format!("{new_instructions}{}", &old_base[split..]);
    updated
        .data
        .insert("base_prompt".to_owned(), Value::String(new_base.clone()));
    if let Some(content) = original.data.get("content").and_then(Value::as_str) {
        let replaced =
            replace_leading_segment(content, &old_base, &new_base, old_prefix, new_instructions);
        updated
            .data
            .insert("content".to_owned(), Value::String(replaced));
    }
    if let Some(Value::Object(message)) = updated.data.get_mut("message")
        && let Some(content) = message
            .get("content")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    {
        let replaced =
            replace_leading_segment(&content, &old_base, &new_base, old_prefix, new_instructions);
        message.insert("content".to_owned(), Value::String(replaced));
    }
    updated
}

fn replace_leading_segment(
    content: &str,
    old_base: &str,
    new_base: &str,
    old_prefix: &str,
    new_instructions: &str,
) -> String {
    if let Some(rest) = content.strip_prefix(old_base) {
        format!("{new_base}{rest}")
    } else if !old_prefix.is_empty()
        && let Some(rest) = content.strip_prefix(old_prefix)
    {
        format!("{new_instructions}{rest}")
    } else {
        content.replacen(old_prefix, new_instructions, 1)
    }
}

fn recompiled_payload_address(
    components: &[(String, String, Object)],
    params: Option<&Map<String, Value>>,
) -> Result<String, String> {
    let mut messages = Vec::new();
    let mut tools = Vec::new();
    let mut tool_choice = Value::String("auto".to_owned());

    for (_, kind, object) in components {
        if kind == "tool_descriptor_set" {
            if let Some(Value::Array(list)) = object.data.get("tools") {
                tools.clone_from(list);
            }
            if let Some(choice) = object.data.get("tool_choice") {
                tool_choice = choice.clone();
            }
        }
        if let Some(message) = object.data.get("message")
            && !message.is_null()
        {
            messages.push(message.clone());
        }
    }

    let model = params
        .and_then(|p| p.get("selected_model"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let max_tokens = params
        .and_then(|p| p.get("max_tokens"))
        .cloned()
        .unwrap_or_else(|| json!(8_192));
    let temperature = params
        .and_then(|p| p.get("temperature"))
        .cloned()
        .unwrap_or_else(|| json!(0.2));

    let mut payload = Map::new();
    payload.insert("model".to_owned(), Value::String(model));
    payload.insert("messages".to_owned(), Value::Array(messages));
    payload.insert("temperature".to_owned(), temperature);
    payload.insert("max_tokens".to_owned(), max_tokens);
    payload.insert("stream_options".to_owned(), json!({"include_usage": true}));

    match params
        .and_then(|p| p.get("thinking"))
        .and_then(Value::as_str)
    {
        Some("none") => {
            payload.insert(
                "chat_template_kwargs".to_owned(),
                json!({"enable_thinking": false}),
            );
        }
        Some(thinking) => {
            payload.insert(
                "reasoning_effort".to_owned(),
                Value::String(thinking.to_owned()),
            );
        }
        None => {}
    }
    if !tools.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools));
        payload.insert("tool_choice".to_owned(), tool_choice);
    }
    if let Some(Value::Object(schema)) = params.and_then(|p| p.get("output_schema")) {
        payload.insert(
            "response_format".to_owned(),
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "ansi_output",
                    "strict": true,
                    "schema": schema,
                }
            }),
        );
    }

    let bytes = canonical_json(&Value::Object(payload))
        .map_err(|error| format!("could not canonicalize request payload: {error}"))?;
    Ok(hash_bytes(&bytes).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_component(kind: &str, data: Value) -> PromptComponentRef {
        let object = Object {
            kind: kind.to_owned(),
            schema: "ansi.prompt_component.v2".to_owned(),
            data: data.as_object().cloned().unwrap(),
            links: Vec::new(),
        };
        let object_id = object.content_address().unwrap().to_string();
        PromptComponentRef {
            object_id,
            kind: kind.to_owned(),
            object,
        }
    }

    fn make_step(
        step: usize,
        components: Vec<PromptComponentRef>,
        params: Map<String, Value>,
    ) -> PromptStep {
        let triples: Vec<(String, String, Object)> = components
            .iter()
            .map(|c| (c.object_id.clone(), c.kind.clone(), c.object.clone()))
            .collect();
        let payload_address = recompiled_payload_address(&triples, Some(&params)).unwrap();
        let links: Vec<String> = components.iter().map(|c| c.object_id.clone()).collect();
        let mut data = Map::new();
        data.insert(
            "payload_address".to_owned(),
            Value::String(payload_address.clone()),
        );
        let prompt = Object {
            kind: "prompt".to_owned(),
            schema: "ansi.prompt.v2".to_owned(),
            data,
            links: links.clone(),
        };
        let prompt_object_id = prompt.content_address().unwrap().to_string();
        let derivation = Derivation {
            producer: PROMPT_BUILDER_PRODUCER.to_owned(),
            output_id: prompt_object_id.clone(),
            input_ids: links,
            params,
        };
        PromptStep {
            step,
            cursor: Some(step as u64),
            prompt_object_id,
            payload_address,
            components,
            derivation: Some(derivation),
        }
    }

    #[test]
    fn step_diff_identifies_shared_prefix_and_new_leaves() {
        let params = json!({"max_tokens": 8192, "selected_model": "gpt-5", "thinking": null})
            .as_object()
            .cloned()
            .unwrap();
        let sys = make_component(
            "system_prompt",
            json!({
                "base_prompt": "Be concise.\n\nRuntime: ANSI Plan 9 OS",
                "content": "Be concise.\n\nRuntime: ANSI Plan 9 OS\n\nToday is 2026-12-08 (Tuesday).",
                "message": {"role": "system", "content": "Be concise.\n\nRuntime: ANSI Plan 9 OS\n\nToday is 2026-12-08 (Tuesday)."},
                "representation": "full"
            }),
        );
        let tools = make_component(
            "tool_descriptor_set",
            json!({"tools": [], "tool_choice": "auto", "representation": "full"}),
        );
        let user = make_component(
            "user_message",
            json!({"message": {"role": "user", "content": "Fix it"}, "representation": "full"}),
        );
        let reply = make_component(
            "assistant_message",
            json!({"message": {"role": "assistant", "content": "Checking"}, "representation": "full"}),
        );
        let result = make_component(
            "tool_result",
            json!({"message": {"role": "tool", "content": "ok"}, "representation": "full"}),
        );

        let s1 = make_step(
            1,
            vec![sys.clone(), tools.clone(), user.clone()],
            params.clone(),
        );
        let s2 = make_step(2, vec![sys, tools, user, reply, result], params);

        let diff = diff_prompt_steps(&s1, &s2);
        assert_eq!(diff.shared_prefix_len, 3);
        assert_eq!(diff.left_total, 3);
        assert_eq!(diff.invalidated_at, None);
        assert_eq!(diff.rows.len(), 5);
        assert_eq!(diff.rows[0].status, DiffRowStatus::CacheHitPrefix);
        assert_eq!(diff.rows[2].status, DiffRowStatus::CacheHitPrefix);
        assert_eq!(diff.rows[3].status, DiffRowStatus::NewLeaf);
        assert_eq!(diff.rows[4].status, DiffRowStatus::NewLeaf);
    }

    #[test]
    fn offline_recompile_matches_when_unchanged_and_invalidates_index_zero_on_edit() {
        let params = json!({"max_tokens": 8192, "selected_model": "gpt-5", "thinking": "medium"})
            .as_object()
            .cloned()
            .unwrap();
        let original_instr = "Line one.\n\nApply a minimal fix.";
        let base_prompt = format!("{original_instr}\n\nRuntime: ANSI Plan 9 OS");
        let full_content = format!("{base_prompt}\n\nToday is 2026-12-08 (Tuesday).");
        let sys = make_component(
            "system_prompt",
            json!({
                "base_prompt": base_prompt,
                "content": full_content,
                "message": {"role": "system", "content": full_content},
                "representation": "full"
            }),
        );
        let user = make_component(
            "user_message",
            json!({"message": {"role": "user", "content": "Fix it"}, "representation": "full"}),
        );
        let step = make_step(1, vec![sys, user], params);

        // Unchanged instructions (even wrapped in YAML frontmatter) produce bit-identical hashes.
        let unchanged = format!("---\nname: Coder\n---\n{original_instr}\n");
        let same = recompile_step_with_instructions(&step, &unchanged).unwrap();
        assert_eq!(same.recompiled_prompt_id, step.prompt_object_id);
        assert_eq!(same.recompiled_payload_address, step.payload_address);
        assert_eq!(same.invalidated_at, None);
        assert_eq!(same.shared_prefix_len, 2);

        // Changing one word flips index 0 and marks downstream rows invalidated.
        let edited = "Line one.\n\nApply a small fix.";
        let changed = recompile_step_with_instructions(&step, edited).unwrap();
        assert_ne!(changed.recompiled_prompt_id, step.prompt_object_id);
        assert_ne!(changed.recompiled_payload_address, step.payload_address);
        assert_eq!(
            changed.invalidated_at,
            Some((0, "system_prompt".to_owned()))
        );
        assert_eq!(changed.rows[0].status, DiffRowStatus::PrefixInvalidated);
        assert_eq!(changed.rows[1].status, DiffRowStatus::InvalidatedDownstream);
    }
}
