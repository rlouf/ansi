//! Takes typed fields out of an agent's frontmatter map, one reader per field,
//! and rejects any field the format does not define.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::error::{AgentSpecError, SpecErrorKind};
use crate::spec::{
    EgressBinding, ExecutorSpec, IngressBinding, ModelSpec, RetrySpec, ScheduleEntry,
};

pub(super) fn take_required_string(
    values: &mut Map<String, Value>,
    field: &'static str,
) -> Result<String, AgentSpecError> {
    let value = values.remove(field);
    let Some(Value::String(value)) = value else {
        return Err(AgentSpecError::new(
            SpecErrorKind::MissingRequiredField,
            Some(field),
            "a non-empty string is required",
        ));
    };
    if value.is_empty() {
        return Err(AgentSpecError::new(
            SpecErrorKind::MissingRequiredField,
            Some(field),
            "a non-empty string is required",
        ));
    }
    Ok(value)
}

pub(super) fn take_bool(
    values: &mut Map<String, Value>,
    field: &'static str,
    default: bool,
) -> Result<bool, AgentSpecError> {
    match values.remove(field) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(value),
        Some(
            Value::Null | Value::Number(_) | Value::String(_) | Value::Array(_) | Value::Object(_),
        ) => Err(invalid_field(field, "expected a boolean")),
    }
}

pub(super) fn take_session(values: &mut Map<String, Value>) -> Result<String, AgentSpecError> {
    match values.remove("session") {
        None | Some(Value::Null) => Ok("per-event".to_owned()),
        Some(Value::String(value)) => {
            if value == "shared" || value == "per-event" || value.contains('{') {
                Ok(value)
            } else {
                Err(invalid_field(
                    "session",
                    "expected shared, per-event, or a template",
                ))
            }
        }
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(invalid_field("session", "expected a string"))
        }
    }
}

pub(super) fn take_model(
    values: &mut Map<String, Value>,
) -> Result<Option<ModelSpec>, AgentSpecError> {
    let value = values.remove("model");
    let Some(value) = value else {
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
        Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) | Value::Null => {
            Err(invalid_field("model", "expected a profile name string"))
        }
    }
}

pub(super) fn take_executor(
    values: &mut Map<String, Value>,
) -> Result<ExecutorSpec, AgentSpecError> {
    let value = values.remove("executor");
    let Some(value) = value else {
        return Ok(ExecutorSpec::default());
    };
    if value == Value::Null {
        return Ok(ExecutorSpec::default());
    }
    if let Value::String(profile) = value {
        return Ok(ExecutorSpec {
            provider: profile,
            config: Map::new(),
        });
    }
    let Value::Object(mut value) = value else {
        return Err(invalid_field(
            "executor",
            "expected a profile string or a legacy object",
        ));
    };
    reject_unknown_fields(&value, &["provider", "config"], "executor")?;
    let provider = take_nested_required_string(&mut value, "provider", "executor")?;
    let config = match value.remove("config") {
        None => Map::new(),
        Some(Value::Object(config)) => config,
        Some(
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_),
        ) => return Err(invalid_field("executor", "config must be an object")),
    };
    Ok(ExecutorSpec { provider, config })
}

fn take_nested_required_string(
    values: &mut Map<String, Value>,
    name: &str,
    parent: &'static str,
) -> Result<String, AgentSpecError> {
    let value = values.remove(name);
    let Some(Value::String(value)) = value else {
        return Err(invalid_field(
            parent,
            format!("{name} must be a non-empty string"),
        ));
    };
    if value.is_empty() {
        return Err(invalid_field(
            parent,
            format!("{name} must be a non-empty string"),
        ));
    }
    Ok(value)
}

pub(super) fn take_string_list(
    values: &mut Map<String, Value>,
    field: &'static str,
) -> Result<Vec<String>, AgentSpecError> {
    let value = values.remove(field);
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value == Value::Null {
        return Ok(Vec::new());
    }
    let Value::Array(values) = value else {
        return Err(invalid_field(field, "expected an array"));
    };
    let mut output = Vec::with_capacity(values.len());
    for value in values {
        let Value::String(value) = value else {
            return Err(invalid_field(field, "items must be non-empty strings"));
        };
        if value.is_empty() {
            return Err(invalid_field(field, "items must be non-empty strings"));
        }
        output.push(value);
    }
    Ok(output)
}

/// Reads `plugins` as a list of names, each granted `read`, or a map from
/// name to the classes granted. Only `read` and `write` can be granted;
/// sensitive and destructive commands follow from `write` and always need
/// a person.
pub(super) fn take_plugins(
    values: &mut Map<String, Value>,
) -> Result<BTreeMap<String, Vec<String>>, AgentSpecError> {
    let Some(value) = values.remove("plugins") else {
        return Ok(BTreeMap::new());
    };
    let mut plugins = BTreeMap::new();
    match value {
        Value::Null => {}
        Value::Array(names) => {
            for name in names {
                let Value::String(name) = name else {
                    return Err(invalid_field("plugins", "items must be plugin names"));
                };
                validate_plugin_name(&name)?;
                plugins.insert(name, vec!["read".to_owned()]);
            }
        }
        Value::Object(entries) => {
            for (name, classes) in entries {
                validate_plugin_name(&name)?;
                let Value::Array(classes) = classes else {
                    return Err(invalid_field(
                        "plugins",
                        format!("{name} must list the classes granted, such as [read, write]"),
                    ));
                };
                let mut granted = vec!["read".to_owned()];
                for class in classes {
                    let Value::String(class) = class else {
                        return Err(invalid_field("plugins", "classes must be read or write"));
                    };
                    if class != "read" && class != "write" {
                        return Err(invalid_field(
                            "plugins",
                            format!("{name} grants {class}; only read and write can be granted"),
                        ));
                    }
                    if !granted.contains(&class) {
                        granted.push(class);
                    }
                }
                granted.sort();
                plugins.insert(name, granted);
            }
        }
        Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            return Err(invalid_field(
                "plugins",
                "expected a list of plugin names or a map from name to classes",
            ));
        }
    }
    Ok(plugins)
}

fn validate_plugin_name(name: &str) -> Result<(), AgentSpecError> {
    let valid = !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        });
    if valid {
        return Ok(());
    }
    Err(invalid_field(
        "plugins",
        format!("{name:?} is not a plugin name; use lowercase letters, digits, and hyphens"),
    ))
}

pub(super) fn take_accepts(
    values: &mut Map<String, Value>,
) -> Result<(Vec<String>, Vec<IngressBinding>), AgentSpecError> {
    let entries = take_event_entries(values, "accepts")?;
    let mut events = Vec::with_capacity(entries.len());
    let mut bindings = Vec::new();
    for entry in entries {
        match entry {
            Value::String(event) if !event.is_empty() => events.push(event),
            Value::Object(mut entry) => {
                reject_unknown_fields(
                    &entry,
                    &["event", "connector", "filter", "idempotency_key"],
                    "accepts",
                )?;
                let event = take_nested_required_string(&mut entry, "event", "accepts")?;
                let connector = take_optional_string(&mut entry, "connector", "accepts")?;
                let filter = take_object(&mut entry, "filter", "accepts")?;
                let idempotency_key =
                    take_optional_string(&mut entry, "idempotency_key", "accepts")?;
                events.push(event.clone());
                bindings.push(IngressBinding {
                    event,
                    connector,
                    filter,
                    idempotency_key,
                });
            }
            Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_) => {
                return Err(invalid_field(
                    "accepts",
                    "items must be non-empty strings or objects",
                ));
            }
        }
    }
    Ok((events, bindings))
}

pub(super) fn take_publishes(
    values: &mut Map<String, Value>,
) -> Result<(Vec<String>, Vec<EgressBinding>), AgentSpecError> {
    let entries = take_event_entries(values, "publishes")?;
    let mut events = Vec::with_capacity(entries.len());
    let mut bindings = Vec::new();
    for entry in entries {
        match entry {
            Value::String(event) if !event.is_empty() => events.push(event),
            Value::Object(mut entry) => {
                if entry.contains_key("filter") {
                    return Err(invalid_field(
                        "publishes",
                        "published event options use 'with'",
                    ));
                }
                reject_unknown_fields(
                    &entry,
                    &["event", "connector", "with", "idempotency_key"],
                    "publishes",
                )?;
                let event = take_nested_required_string(&mut entry, "event", "publishes")?;
                let connector = take_optional_string(&mut entry, "connector", "publishes")?;
                let options = take_object(&mut entry, "with", "publishes")?;
                let idempotency_key =
                    take_optional_string(&mut entry, "idempotency_key", "publishes")?;
                events.push(event.clone());
                bindings.push(EgressBinding {
                    event,
                    connector,
                    options,
                    idempotency_key,
                });
            }
            Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_) => {
                return Err(invalid_field(
                    "publishes",
                    "items must be non-empty strings or objects",
                ));
            }
        }
    }
    Ok((events, bindings))
}

fn take_event_entries(
    values: &mut Map<String, Value>,
    field: &'static str,
) -> Result<Vec<Value>, AgentSpecError> {
    let value = values.remove(field);
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value == Value::Null {
        return Ok(Vec::new());
    }
    let Value::Array(value) = value else {
        return Err(invalid_field(field, "expected an array"));
    };
    Ok(value)
}

fn take_object(
    values: &mut Map<String, Value>,
    name: &str,
    parent: &'static str,
) -> Result<Map<String, Value>, AgentSpecError> {
    match values.remove(name) {
        None => Ok(Map::new()),
        Some(Value::Object(value)) => Ok(value),
        Some(
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_),
        ) => Err(invalid_field(parent, format!("{name} must be an object"))),
    }
}

fn take_optional_string(
    values: &mut Map<String, Value>,
    name: &str,
    parent: &'static str,
) -> Result<Option<String>, AgentSpecError> {
    match values.remove(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value)),
        Some(
            Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_)
            | Value::Object(_),
        ) => Err(invalid_field(
            parent,
            format!("{name} must be a non-empty string"),
        )),
    }
}

pub(super) fn take_schedules(
    values: &mut Map<String, Value>,
) -> Result<Vec<ScheduleEntry>, AgentSpecError> {
    let value = values.remove("schedules");
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value == Value::Null {
        return Ok(Vec::new());
    }
    let Value::Array(values) = value else {
        return Err(invalid_field("schedules", "expected an array"));
    };
    let mut schedules = Vec::with_capacity(values.len());
    for value in values {
        let Value::Object(mut value) = value else {
            return Err(invalid_field("schedules", "items must be objects"));
        };
        if value.contains_key("event") {
            return Err(invalid_field("schedules", "event is not supported"));
        }
        if value.contains_key("payload") {
            return Err(invalid_field("schedules", "payload is not supported"));
        }
        let cron = take_nested_required_string(&mut value, "cron", "schedules")?;
        let timezone = take_optional_string(&mut value, "timezone", "schedules")?;
        let catchup = take_optional_string(&mut value, "catchup", "schedules")?;
        if let Some(catchup) = &catchup
            && catchup != "latest"
        {
            return Err(invalid_field("schedules", "catchup must be latest"));
        }
        schedules.push(ScheduleEntry {
            cron,
            timezone,
            catchup,
        });
    }
    Ok(schedules)
}

pub(super) fn take_retry(
    values: &mut Map<String, Value>,
) -> Result<Option<RetrySpec>, AgentSpecError> {
    let value = values.remove("retry");
    let Some(value) = value else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    let Value::Object(mut value) = value else {
        return Err(invalid_field("retry", "expected an object"));
    };
    reject_unknown_fields(&value, &["max_attempts", "backoff_seconds"], "retry")?;
    let max_attempts = match value.remove("max_attempts") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => {
            let Some(number) = number.as_u64() else {
                return Err(invalid_field(
                    "retry",
                    "max_attempts must be a positive integer",
                ));
            };
            if number == 0 {
                return Err(invalid_field(
                    "retry",
                    "max_attempts must be a positive integer",
                ));
            }
            Some(number)
        }
        Some(Value::Bool(_) | Value::String(_) | Value::Array(_) | Value::Object(_)) => {
            return Err(invalid_field(
                "retry",
                "max_attempts must be a positive integer",
            ));
        }
    };
    let backoff_seconds = match value.remove("backoff_seconds") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => {
            let Some(number) = number.as_f64() else {
                return Err(invalid_field(
                    "retry",
                    "backoff_seconds must be a non-negative number",
                ));
            };
            if !number.is_finite() || number < 0.0 {
                return Err(invalid_field(
                    "retry",
                    "backoff_seconds must be a non-negative number",
                ));
            }
            Some(number)
        }
        Some(Value::Bool(_) | Value::String(_) | Value::Array(_) | Value::Object(_)) => {
            return Err(invalid_field(
                "retry",
                "backoff_seconds must be a non-negative number",
            ));
        }
    };
    Ok(Some(RetrySpec {
        max_attempts,
        backoff_seconds,
    }))
}

pub(super) fn take_base_dir(
    values: &mut Map<String, Value>,
) -> Result<Option<PathBuf>, AgentSpecError> {
    match values.remove("base_dir") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            if value.trim().is_empty() {
                return Err(invalid_field("base_dir", "expected a path string"));
            }
            Ok(Some(PathBuf::from(value)))
        }
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(invalid_field("base_dir", "expected a path string"))
        }
    }
}

pub(super) fn take_locks(values: &mut Map<String, Value>) -> Result<Vec<String>, AgentSpecError> {
    let Some(value) = values.remove("locks") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    if let Some(value) = value.as_str() {
        if value.is_empty() {
            return Err(invalid_field("locks", "lock identities must be non-empty"));
        }
        return Ok(vec![value.to_owned()]);
    }
    let Some(values) = value.as_array() else {
        return Err(invalid_field(
            "locks",
            "expected a string or list of strings",
        ));
    };
    let mut locks = Vec::new();
    for value in values {
        let Some(value) = value.as_str() else {
            return Err(invalid_field("locks", "expected a list of strings"));
        };
        if value.is_empty() {
            return Err(invalid_field("locks", "lock identities must be non-empty"));
        }
        if !locks.contains(&value.to_owned()) {
            locks.push(value.to_owned());
        }
    }
    Ok(locks)
}

pub(super) fn reject_unknown_fields(
    values: &Map<String, Value>,
    allowed: &[&str],
    field: &'static str,
) -> Result<(), AgentSpecError> {
    for key in values.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid_field(field, format!("unsupported field {key:?}")));
        }
    }
    Ok(())
}

pub(super) fn invalid_field(field: &'static str, detail: impl Into<String>) -> AgentSpecError {
    AgentSpecError::new(SpecErrorKind::InvalidField, Some(field), detail)
}
