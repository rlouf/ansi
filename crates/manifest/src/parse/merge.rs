//! Resolves `extends:` inheritance by deterministically merging a parent and
//! child [`AgentSpec`] into a self-consistent, re-parsed [`AgentSpec`].
//!
//! Materializing the merged frontmatter and instructions into `source` keeps
//! `ProjectRevision::validate`'s re-parse invariant intact without special cases.

use serde_json::{Map, Value};

use crate::error::AgentSpecError;
use crate::spec::AgentSpec;

use super::fields::invalid_field;
use super::{parse_agent, parse_frontmatter, split_frontmatter};

/// Merges `child` on top of `parent` for `extends:` inheritance.
///
/// - Grouped `model`, `context`, and `limits` merge field-by-field (child wins).
/// - Top-level scalar/list fields (`session`, `skills`, `plugins`, `writes`,
///   `landing`, `accepts`, `publishes`, `schedules`, `retry`, `jobs`, `locks`,
///   `base_dir`, `executor`) inherit from `parent` when omitted by `child` and
///   are replaced when explicitly set by `child`.
/// - `name` and `description` come from `child` (falling back to `parent`'s
///   description when `child` omits it; `name` defaults to `child.slug`).
/// - `instructions` concatenate `parent` followed by `child` when both are non-empty.
/// - `extends` is stripped from the materialized output so the result is self-contained.
///
/// # Errors
///
/// Returns [`AgentSpecError`] when either source cannot be parsed or the merged
/// declaration fails validation.
pub fn merge_agent_specs(
    parent: &AgentSpec,
    child: &AgentSpec,
) -> Result<AgentSpec, AgentSpecError> {
    let (parent_fm_raw, parent_body) = split_frontmatter(&parent.source)?;
    let (child_fm_raw, child_body) = split_frontmatter(&child.source)?;
    let mut merged = parse_frontmatter(parent_fm_raw)?;
    let child_fm = parse_frontmatter(child_fm_raw)?;

    merged.remove("extends");
    // Identity belongs to the child unless explicitly authored on the child.
    merged.remove("name");

    // If child specifies `limits.steps`, drop inherited legacy `max_model_calls`
    // (and vice versa) so merged frontmatter never violates mutual exclusion.
    let child_sets_steps = child_fm
        .get("limits")
        .and_then(Value::as_object)
        .is_some_and(|limits| limits.get("steps").is_some_and(|v| !v.is_null()));
    let child_sets_max_calls = child_fm
        .get("max_model_calls")
        .is_some_and(|v| !v.is_null());
    if child_sets_steps {
        merged.remove("max_model_calls");
    }
    if child_sets_max_calls && let Some(Value::Object(limits)) = merged.get_mut("limits") {
        limits.remove("steps");
    }

    for (key, value) in child_fm {
        if key == "extends" {
            continue;
        }
        match key.as_str() {
            "model" => merge_model_value(&mut merged, value),
            "context" => merge_context_value(&mut merged, value),
            "limits" => merge_object_value(&mut merged, "limits", value),
            _ => {
                merged.insert(key, value);
            }
        }
    }

    let instructions = merge_instructions(parent_body, child_body);
    let yaml_value = json_to_yaml(Value::Object(merged))?;
    let yaml = yaml_serde::to_string(&yaml_value).map_err(|error| {
        invalid_field("extends", format!("cannot encode merged agent: {error}"))
    })?;
    let yaml = yaml.strip_prefix("---\n").unwrap_or(&yaml);
    let source = format!("---\n{yaml}---\n{instructions}");
    parse_agent(&child.slug, source.as_bytes())
}

fn json_to_yaml(value: Value) -> Result<yaml_serde::Value, AgentSpecError> {
    match value {
        Value::Null => Ok(yaml_serde::Value::Null),
        Value::Bool(b) => Ok(yaml_serde::Value::Bool(b)),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Ok(yaml_serde::Value::Number(yaml_serde::Number::from(u)))
            } else if let Some(i) = n.as_i64() {
                Ok(yaml_serde::Value::Number(yaml_serde::Number::from(i)))
            } else if let Some(f) = n.as_f64() {
                Ok(yaml_serde::Value::Number(yaml_serde::Number::from(f)))
            } else {
                Err(invalid_field(
                    "extends",
                    "number cannot be represented in YAML",
                ))
            }
        }
        Value::String(s) => Ok(yaml_serde::Value::String(s)),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_yaml(item)?);
            }
            Ok(yaml_serde::Value::Sequence(out))
        }
        Value::Object(map) => {
            let mut out = yaml_serde::Mapping::with_capacity(map.len());
            for (k, v) in map {
                out.insert(yaml_serde::Value::String(k), json_to_yaml(v)?);
            }
            Ok(yaml_serde::Value::Mapping(out))
        }
    }
}

fn merge_model_value(merged: &mut Map<String, Value>, child: Value) {
    if child.is_null() {
        merged.insert("model".to_owned(), Value::Null);
        return;
    }
    let parent_obj = match merged.remove("model") {
        Some(Value::String(profile)) => {
            let mut map = Map::new();
            map.insert("profile".to_owned(), Value::String(profile));
            Some(map)
        }
        Some(Value::Object(map)) => Some(map),
        _ => None,
    };
    let child_obj = match child {
        Value::String(profile) => {
            let mut map = Map::new();
            map.insert("profile".to_owned(), Value::String(profile));
            map
        }
        Value::Object(map) => map,
        other => {
            merged.insert("model".to_owned(), other);
            return;
        }
    };
    let mut combined = parent_obj.unwrap_or_default();
    for (k, v) in child_obj {
        combined.insert(k, v);
    }
    merged.insert("model".to_owned(), Value::Object(combined));
}

fn merge_context_value(merged: &mut Map<String, Value>, child: Value) {
    let Value::Object(child_obj) = child else {
        merged.insert("context".to_owned(), child);
        return;
    };
    let mut combined = match merged.remove("context") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    if child_obj
        .get("trim_large_outputs")
        .is_some_and(|v| !v.is_null())
    {
        combined.remove("drop_oldest_tokens");
    }
    if child_obj
        .get("drop_oldest_tokens")
        .is_some_and(|v| !v.is_null())
    {
        combined.remove("trim_large_outputs");
    }
    for (k, v) in child_obj {
        combined.insert(k, v);
    }
    merged.insert("context".to_owned(), Value::Object(combined));
}

fn merge_object_value(merged: &mut Map<String, Value>, key: &str, child: Value) {
    let Value::Object(child_obj) = child else {
        merged.insert(key.to_owned(), child);
        return;
    };
    let mut combined = match merged.remove(key) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    for (k, v) in child_obj {
        combined.insert(k, v);
    }
    merged.insert(key.to_owned(), Value::Object(combined));
}

fn merge_instructions(parent: &str, child: &str) -> String {
    let parent_trimmed = parent.trim();
    let child_trimmed = child.trim();
    match (parent_trimmed.is_empty(), child_trimmed.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{parent_trimmed}\n"),
        (true, false) => format!("{child_trimmed}\n"),
        (false, false) => format!("{parent_trimmed}\n\n{child_trimmed}\n"),
    }
}
