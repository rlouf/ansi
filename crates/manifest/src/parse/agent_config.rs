//! Parses grouped `model`, `context`, `limits`, and `extends` agent frontmatter.
//!
//! Keeping these structured configuration readers apart from the legacy field
//! parsers keeps each module focused and under the chapter length guideline.

use serde_json::{Map, Value};

use crate::error::AgentSpecError;
use crate::runner::{RunnerKind, RunnerSpec};
use crate::spec::{BashOutputSpec, BashTruncationSpec, ContextSpec, LimitsSpec, ModelSpec};

use super::fields::{invalid_field, reject_unknown_fields};
use super::validate_slug;

const MIN_COMMAND_TIMEOUT_SECONDS: f64 = 1.0;
const MAX_COMMAND_TIMEOUT_SECONDS: f64 = 86_400.0;
const MAX_HOOK_RETRIES: u64 = 10;

pub(super) fn take_runner(
    values: &mut Map<String, Value>,
) -> Result<Option<RunnerSpec>, AgentSpecError> {
    let Some(value) = values.remove("runner") else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    let spec = match value {
        Value::String(raw) => {
            let kind = RunnerKind::parse(raw.trim()).ok_or_else(|| {
                invalid_field(
                    "runner",
                    format!("unknown runner {raw:?}; expected native, claude, codex, or acp"),
                )
            })?;
            RunnerSpec::new(kind)
        }
        Value::Object(mut object) => {
            reject_unknown_fields(&object, &["kind", "command"], "runner")?;
            let kind = match object.remove("kind") {
                Some(Value::String(raw)) => RunnerKind::parse(raw.trim()).ok_or_else(|| {
                    invalid_field(
                        "runner",
                        format!("unknown runner {raw:?}; expected native, claude, codex, or acp"),
                    )
                })?,
                _ => {
                    return Err(invalid_field(
                        "runner",
                        "object must specify kind (native, claude, codex, or acp)",
                    ));
                }
            };
            let command = match object.remove("command") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        match item {
                            Value::String(part) if !part.trim().is_empty() => out.push(part),
                            _ => {
                                return Err(invalid_field(
                                    "runner",
                                    "command must be a list of non-empty strings",
                                ));
                            }
                        }
                    }
                    out
                }
                Some(_) => {
                    return Err(invalid_field(
                        "runner",
                        "command must be a list of non-empty strings",
                    ));
                }
            };
            RunnerSpec { kind, command }
        }
        Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Null => {
            return Err(invalid_field(
                "runner",
                "expected a runner name string or configuration object",
            ));
        }
    };
    if spec.kind == RunnerKind::Native && !spec.command.is_empty() {
        return Err(invalid_field(
            "runner",
            "native runner does not accept a custom command",
        ));
    }
    if spec.kind == RunnerKind::Acp && spec.command.is_empty() {
        return Err(invalid_field(
            "runner",
            "acp runner requires a non-empty command list",
        ));
    }
    Ok(Some(spec))
}

pub(super) fn take_extends(
    values: &mut Map<String, Value>,
    self_slug: &str,
) -> Result<Option<String>, AgentSpecError> {
    let Some(value) = values.remove("extends") else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    let Value::String(parent) = value else {
        return Err(invalid_field("extends", "expected an agent slug string"));
    };
    let parent = validate_slug(&parent)
        .map_err(|_| invalid_field("extends", "must be a valid agent slug [a-z0-9_-]+"))?;
    if parent == self_slug {
        return Err(invalid_field("extends", "an agent cannot extend itself"));
    }
    Ok(Some(parent))
}

pub(super) fn take_model(
    values: &mut Map<String, Value>,
) -> Result<Option<ModelSpec>, AgentSpecError> {
    let Some(value) = values.remove("model") else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    match value {
        Value::String(profile) => {
            if profile.trim().is_empty() {
                return Err(invalid_field("model", "must not be empty"));
            }
            Ok(Some(ModelSpec::new(profile)))
        }
        Value::Object(mut object) => {
            reject_unknown_fields(
                &object,
                &["profile", "temperature", "thinking", "max_tokens"],
                "model",
            )?;
            let profile = take_opt_non_empty_string(&mut object, "profile", "model")?;
            let temperature = take_temperature(&mut object)?;
            let thinking = take_opt_non_empty_string(&mut object, "thinking", "model")?;
            let max_tokens = take_opt_positive_u64(&mut object, "max_tokens", "model")?;
            let spec = ModelSpec {
                profile,
                temperature,
                thinking,
                max_tokens,
            };
            if spec.is_empty() {
                return Err(invalid_field(
                    "model",
                    "object must specify at least one of profile, temperature, thinking, or max_tokens",
                ));
            }
            Ok(Some(spec))
        }
        Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Null => Err(invalid_field(
            "model",
            "expected a profile name string or a model configuration object",
        )),
    }
}

pub(super) fn take_context(
    values: &mut Map<String, Value>,
) -> Result<Option<ContextSpec>, AgentSpecError> {
    let Some(value) = values.remove("context") else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    let Value::Object(mut object) = value else {
        return Err(invalid_field("context", "expected an object"));
    };
    reject_unknown_fields(
        &object,
        &[
            "keep_turns",
            "trim_large_outputs",
            "drop_oldest_tokens",
            "bash_output",
        ],
        "context",
    )?;
    let keep_turns = take_opt_positive_usize(&mut object, "keep_turns", "context")?;
    let trim_large_outputs = take_opt_positive_usize(&mut object, "trim_large_outputs", "context")?;
    let drop_oldest_tokens = take_opt_positive_usize(&mut object, "drop_oldest_tokens", "context")?;
    if trim_large_outputs.is_some() && drop_oldest_tokens.is_some() {
        return Err(invalid_field(
            "context",
            "cannot set both trim_large_outputs and drop_oldest_tokens",
        ));
    }
    let bash_output = take_bash_output(&mut object)?;
    Ok(Some(ContextSpec {
        keep_turns,
        trim_large_outputs,
        drop_oldest_tokens,
        bash_output,
    }))
}

pub(super) fn take_limits(
    values: &mut Map<String, Value>,
) -> Result<Option<LimitsSpec>, AgentSpecError> {
    let Some(value) = values.remove("limits") else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    let Value::Object(mut object) = value else {
        return Err(invalid_field("limits", "expected an object"));
    };
    reject_unknown_fields(
        &object,
        &["steps", "command_timeout", "hook_retries"],
        "limits",
    )?;
    let steps = take_opt_positive_u64(&mut object, "steps", "limits")?;
    let command_timeout_seconds = take_command_timeout(&mut object)?;
    let hook_retries = take_hook_retries(&mut object)?;
    Ok(Some(LimitsSpec {
        steps,
        command_timeout_seconds,
        hook_retries,
    }))
}

fn take_opt_non_empty_string(
    object: &mut Map<String, Value>,
    key: &str,
    parent: &'static str,
) -> Result<Option<String>, AgentSpecError> {
    match object.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value)),
        Some(_) => Err(invalid_field(
            parent,
            format!("{key} must be a non-empty string"),
        )),
    }
}

fn take_temperature(object: &mut Map<String, Value>) -> Result<Option<f64>, AgentSpecError> {
    match object.remove("temperature") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let Some(value) = number.as_f64() else {
                return Err(invalid_field(
                    "model",
                    "temperature must be a finite number between 0.0 and 2.0",
                ));
            };
            if !value.is_finite() || !(0.0..=2.0).contains(&value) {
                return Err(invalid_field(
                    "model",
                    "temperature must be a finite number between 0.0 and 2.0",
                ));
            }
            Ok(Some(value))
        }
        Some(_) => Err(invalid_field(
            "model",
            "temperature must be a finite number between 0.0 and 2.0",
        )),
    }
}

fn take_opt_positive_u64(
    object: &mut Map<String, Value>,
    key: &str,
    parent: &'static str,
) -> Result<Option<u64>, AgentSpecError> {
    match object.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) if value > 0 => Ok(Some(value)),
            _ => Err(invalid_field(
                parent,
                format!("{key} must be a positive integer"),
            )),
        },
        Some(_) => Err(invalid_field(
            parent,
            format!("{key} must be a positive integer"),
        )),
    }
}

fn take_opt_positive_usize(
    object: &mut Map<String, Value>,
    key: &str,
    parent: &'static str,
) -> Result<Option<usize>, AgentSpecError> {
    let Some(value) = take_opt_positive_u64(object, key, parent)? else {
        return Ok(None);
    };
    let value =
        usize::try_from(value).map_err(|_| invalid_field(parent, format!("{key} is too large")))?;
    Ok(Some(value))
}

fn take_bash_output(
    object: &mut Map<String, Value>,
) -> Result<Option<BashOutputSpec>, AgentSpecError> {
    let Some(value) = object.remove("bash_output") else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    match value {
        Value::Number(number) => {
            let max_chars = number
                .as_u64()
                .filter(|value| *value > 0)
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| {
                    invalid_field("context", "bash_output must be a positive integer")
                })?;
            Ok(Some(BashOutputSpec {
                truncation: BashTruncationSpec::HeadTail,
                max_chars,
            }))
        }
        Value::String(raw) => {
            let mut parts = raw.split_whitespace();
            let Some(first) = parts.next() else {
                return Err(invalid_field(
                    "context",
                    "bash_output must be '<mode> <chars>' (e.g. 'head_tail 12000')",
                ));
            };
            let Some(second) = parts.next() else {
                return Err(invalid_field(
                    "context",
                    "bash_output must be '<mode> <chars>' (e.g. 'head_tail 12000')",
                ));
            };
            if parts.next().is_some() {
                return Err(invalid_field(
                    "context",
                    "bash_output must be '<mode> <chars>' (e.g. 'head_tail 12000')",
                ));
            }
            let truncation = parse_truncation_mode(first)?;
            let max_chars = second
                .replace('_', "")
                .parse::<usize>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    invalid_field(
                        "context",
                        "bash_output character limit must be a positive integer",
                    )
                })?;
            Ok(Some(BashOutputSpec {
                truncation,
                max_chars,
            }))
        }
        Value::Object(mut map) => {
            reject_unknown_fields(&map, &["truncation", "max_chars"], "context")?;
            let truncation = match map.remove("truncation") {
                None | Some(Value::Null) => BashTruncationSpec::HeadTail,
                Some(Value::String(mode)) => parse_truncation_mode(&mode)?,
                Some(_) => {
                    return Err(invalid_field(
                        "context",
                        "bash_output.truncation must be 'head_tail', 'head', or 'tail'",
                    ));
                }
            };
            let Some(max_chars) = take_opt_positive_usize(&mut map, "max_chars", "context")? else {
                return Err(invalid_field(
                    "context",
                    "bash_output object must specify a positive max_chars",
                ));
            };
            Ok(Some(BashOutputSpec {
                truncation,
                max_chars,
            }))
        }
        Value::Bool(_) | Value::Array(_) | Value::Null => Err(invalid_field(
            "context",
            "bash_output must be an integer, '<mode> <chars>' string, or object",
        )),
    }
}

fn parse_truncation_mode(mode: &str) -> Result<BashTruncationSpec, AgentSpecError> {
    match mode {
        "head_tail" => Ok(BashTruncationSpec::HeadTail),
        "head" => Ok(BashTruncationSpec::Head),
        "tail" => Ok(BashTruncationSpec::Tail),
        _ => Err(invalid_field(
            "context",
            format!(
                "unsupported bash_output truncation {mode:?}; expected head_tail, head, or tail"
            ),
        )),
    }
}

fn take_command_timeout(object: &mut Map<String, Value>) -> Result<Option<f64>, AgentSpecError> {
    let Some(value) = object.remove("command_timeout") else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    let seconds = match value {
        Value::Number(number) => number
            .as_f64()
            .ok_or_else(|| invalid_field("limits", "command_timeout must be a finite duration"))?,
        Value::String(raw) => parse_duration_seconds(&raw)?,
        _ => {
            return Err(invalid_field(
                "limits",
                "command_timeout must be seconds or a duration like '120s' or '2m'",
            ));
        }
    };
    if !seconds.is_finite()
        || !(MIN_COMMAND_TIMEOUT_SECONDS..=MAX_COMMAND_TIMEOUT_SECONDS).contains(&seconds)
    {
        return Err(invalid_field(
            "limits",
            format!(
                "command_timeout must be between {MIN_COMMAND_TIMEOUT_SECONDS}s and {MAX_COMMAND_TIMEOUT_SECONDS}s"
            ),
        ));
    }
    Ok(Some(seconds))
}

fn parse_duration_seconds(raw: &str) -> Result<f64, AgentSpecError> {
    let trimmed = raw.trim();
    if let Some(minutes) = trimmed.strip_suffix('m') {
        let value = minutes
            .trim()
            .parse::<f64>()
            .map_err(|_| invalid_field("limits", format!("invalid command_timeout {raw:?}")))?;
        return Ok(value * 60.0);
    }
    if let Some(seconds) = trimmed.strip_suffix('s') {
        return seconds
            .trim()
            .parse::<f64>()
            .map_err(|_| invalid_field("limits", format!("invalid command_timeout {raw:?}")));
    }
    trimmed
        .parse::<f64>()
        .map_err(|_| invalid_field("limits", format!("invalid command_timeout {raw:?}")))
}

fn take_hook_retries(object: &mut Map<String, Value>) -> Result<Option<u64>, AgentSpecError> {
    match object.remove("hook_retries") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) if value <= MAX_HOOK_RETRIES => Ok(Some(value)),
            _ => Err(invalid_field(
                "limits",
                format!("hook_retries must be an integer between 0 and {MAX_HOOK_RETRIES}"),
            )),
        },
        Some(_) => Err(invalid_field(
            "limits",
            format!("hook_retries must be an integer between 0 and {MAX_HOOK_RETRIES}"),
        )),
    }
}
