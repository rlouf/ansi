//! Loads and parses authored agent Markdown into declaration values.

use std::fs;
use std::path::Path;

use ansi_substrate::hash_bytes;
use serde_json::{Map, Number, Value};
use yaml_serde::Value as YamlValue;

use crate::error::{AgentSpecError, SpecErrorKind};
use crate::spec::{AgentSpec, JobsSpec, scheduled_event_type};

mod agent_config;
mod fields;
mod merge;
mod skill;

use agent_config::{take_context, take_extends, take_limits, take_model, take_runner};
use fields::{
    invalid_field, reject_unknown_fields, take_base_dir, take_bool, take_description,
    take_executor, take_locks, take_mounts, take_name, take_plugins, take_publishes, take_retry,
    take_schedules, take_session, take_string_list, take_subscribes,
};
pub use merge::merge_agent_specs;
pub use skill::{SkillSpec, parse_skill};

/// Loads one authored agent from a Markdown file (`agents/<slug>.md`) or an
/// agent directory (`agents/<slug>` containing `AGENT.md`, or `agents/<slug>/AGENT.md`).
///
/// The file stem or directory name supplies the agent slug. The source file is
/// read once, and failures retain the supplied path for diagnostics.
///
/// # Errors
///
/// Returns [`AgentSpecError`] when the path cannot be read, its name does not
/// produce a valid slug, or its contents are invalid.
///
/// [`AgentSpecError`]: crate::AgentSpecError
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
///
/// let spec = ansi_manifest::load_agent(Path::new("agents/worker.md"))?;
/// assert_eq!(spec.slug, "worker");
/// # Ok::<(), ansi_manifest::AgentSpecError>(())
/// ```
pub fn load_agent(path: &Path) -> Result<AgentSpec, AgentSpecError> {
    let (file_path, slug) = resolve_agent_path(path)?;
    let source = fs::read(&file_path).map_err(|error| {
        AgentSpecError::new(SpecErrorKind::Io, None, error.to_string()).with_path(&file_path)
    })?;
    parse_agent(&slug, &source).map_err(|error| error.with_path(&file_path))
}

/// Parses one authored agent from exact UTF-8 Markdown bytes.
///
/// The function performs no filesystem access. `slug` supplies the agent
/// identity used by schedule events.
///
/// # Errors
///
/// Returns [`AgentSpecError`] when the slug, source, frontmatter, or declaration
/// values are invalid.
///
/// [`AgentSpecError`]: crate::AgentSpecError
///
/// # Examples
///
/// ```
/// let spec = ansi_manifest::parse_agent(
///     "worker",
///     b"---\nname: Worker\ndescription: Does work.\n---\nWork.\n",
/// )?;
/// assert_eq!(spec.instructions, "Work.\n");
/// # Ok::<(), ansi_manifest::AgentSpecError>(())
/// ```
pub fn parse_agent(slug: &str, source: &[u8]) -> Result<AgentSpec, AgentSpecError> {
    let slug = validate_slug(slug)?;
    let content = std::str::from_utf8(source).map_err(|error| {
        AgentSpecError::new(SpecErrorKind::InvalidUtf8, None, error.to_string())
    })?;
    let (frontmatter, instructions) = split_frontmatter(content)?;
    let mut frontmatter = parse_frontmatter(frontmatter)?;

    let skills_inherit = !frontmatter.contains_key("skills");
    let extends = take_extends(&mut frontmatter, &slug)?;
    let name = take_name(&mut frontmatter, &slug)?;
    let description = take_description(&mut frontmatter)?;
    let enabled = take_bool(&mut frontmatter, "enabled", true)?;
    let session = take_session(&mut frontmatter)?;
    let model = take_model(&mut frontmatter)?;
    let executor = take_executor(&mut frontmatter)?;
    let mut subscribes = take_subscribes(&mut frontmatter)?;
    let mut publishes = take_publishes(&mut frontmatter)?;
    let skills = take_string_list(&mut frontmatter, "skills")?;
    let schedules = take_schedules(&mut frontmatter)?;
    let retry = take_retry(&mut frontmatter)?;
    let base_dir = take_base_dir(&mut frontmatter)?;
    let locks = take_locks(&mut frontmatter)?;
    let plugins = take_plugins(&mut frontmatter)?;
    let mounts = take_mounts(&mut frontmatter, &slug)?;
    let jobs = take_jobs(&mut frontmatter)?;
    let max_model_calls = take_positive_integer(&mut frontmatter, "max_model_calls")?;
    let context = take_context(&mut frontmatter)?;
    let limits = take_limits(&mut frontmatter)?;
    let runner = take_runner(&mut frontmatter)?;
    let output = take_output(&mut frontmatter)?;
    let input = take_input(&mut frontmatter)?;

    if max_model_calls.is_some() && limits.as_ref().and_then(|l| l.steps).is_some() {
        return Err(invalid_field(
            "limits",
            "cannot specify both limits.steps and max_model_calls",
        ));
    }
    if let Some(runner_spec) = &runner
        && !runner_spec.is_native()
    {
        if context.is_some() {
            return Err(invalid_field(
                "context",
                format!(
                    "context settings are only supported by the native runner, not {:?}",
                    runner_spec.kind.as_str()
                ),
            ));
        }
        if max_model_calls.is_some() {
            return Err(invalid_field(
                "max_model_calls",
                format!(
                    "max_model_calls is only supported by the native runner, not {:?}",
                    runner_spec.kind.as_str()
                ),
            ));
        }
        if let Some(limits_spec) = &limits {
            if limits_spec.steps.is_some() {
                return Err(invalid_field(
                    "limits",
                    format!(
                        "limits.steps is only supported by the native runner, not {:?}",
                        runner_spec.kind.as_str()
                    ),
                ));
            }
            if limits_spec.hook_retries.is_some() {
                return Err(invalid_field(
                    "limits",
                    format!(
                        "limits.hook_retries is only supported by the native runner, not {:?}",
                        runner_spec.kind.as_str()
                    ),
                ));
            }
        }
        if output.is_some() {
            return Err(invalid_field(
                "output",
                format!(
                    "structured output schema is only supported by the native runner, not {:?}",
                    runner_spec.kind.as_str()
                ),
            ));
        }
    }

    if !schedules.is_empty() {
        let scheduled = scheduled_event_type(&slug);
        if !subscribes.iter().any(|sub| sub.event == scheduled) {
            subscribes.push(crate::spec::SubscriptionSpec::new(scheduled));
        }
    }
    if let Some(event) = output.as_ref().and_then(|o| o.event.as_ref())
        && !publishes.contains(event)
    {
        publishes.push(event.clone());
    }

    Ok(AgentSpec {
        slug,
        name,
        description,
        instructions: instructions.to_owned(),
        source: content.to_owned(),
        content_address: hash_bytes(source),
        enabled,
        session,
        model,
        executor,
        subscribes,
        publishes,
        skills,
        skills_inherit,
        schedules,
        retry,
        base_dir,
        locks,
        plugins,
        mounts,
        jobs,
        max_model_calls,
        extends,
        context,
        limits,
        runner,
        output,
        input,
        extensions: frontmatter,
    })
}

fn take_input(
    values: &mut Map<String, Value>,
) -> Result<Option<crate::spec::InputSpec>, AgentSpecError> {
    let Some(value) = values.remove("input") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Value::Object(mut map) = value else {
        return Err(invalid_field("input", "must be an object"));
    };
    reject_unknown_fields(&map, &["schema"], "input")?;
    let Some(Value::Object(schema)) = map.remove("schema") else {
        return Err(invalid_field(
            "input.schema",
            "must be a JSON Schema object",
        ));
    };
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&Value::Object(schema.clone()))
        .map_err(|error| invalid_field("input.schema", error.to_string()))?;
    Ok(Some(crate::spec::InputSpec { schema }))
}

fn take_output(
    values: &mut Map<String, Value>,
) -> Result<Option<crate::spec::OutputSpec>, AgentSpecError> {
    let Some(value) = values.remove("output") else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    let Value::Object(mut map) = value else {
        return Err(invalid_field("output", "must be an object"));
    };
    for key in map.keys() {
        if !matches!(key.as_str(), "event" | "schema") {
            return Err(invalid_field(
                "output",
                format!("unknown field {key:?}; expected 'event' or 'schema'"),
            ));
        }
    }
    let event = match map.remove("event") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s),
        Some(_) => {
            return Err(invalid_field("output.event", "must be a non-empty string"));
        }
    };
    let schema = match map.remove("schema") {
        Some(Value::Object(obj)) => obj,
        _ => {
            return Err(invalid_field(
                "output.schema",
                "must be a JSON Schema object",
            ));
        }
    };
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&Value::Object(schema.clone()))
        .map_err(|error| invalid_field("output.schema", error.to_string()))?;
    Ok(Some(crate::spec::OutputSpec { event, schema }))
}

fn take_jobs(values: &mut Map<String, Value>) -> Result<Option<JobsSpec>, AgentSpecError> {
    let Some(value) = values.remove("jobs") else {
        return Ok(None);
    };
    if value == Value::Null {
        return Ok(None);
    }
    let Value::Object(mut value) = value else {
        return Err(invalid_field("jobs", "expected an object"));
    };
    reject_unknown_fields(
        &value,
        &["max_depth", "max_outstanding", "max_executing"],
        "jobs",
    )?;
    let max_depth = take_positive_integer(&mut value, "jobs.max_depth")?;
    let max_outstanding = take_positive_integer(&mut value, "jobs.max_outstanding")?;
    let max_executing = take_positive_integer(&mut value, "jobs.max_executing")?;
    Ok(Some(JobsSpec {
        max_depth,
        max_outstanding,
        max_executing,
    }))
}

/// Removes `field` (its last dotted segment names the map key) and requires
/// a positive integer when it is present.
fn take_positive_integer(
    values: &mut Map<String, Value>,
    field: &'static str,
) -> Result<Option<u64>, AgentSpecError> {
    let key = field.rsplit('.').next().unwrap_or(field);
    match values.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(number) if number > 0 => Ok(Some(number)),
            _ => Err(invalid_field(field, "must be a positive integer")),
        },
        Some(_) => Err(invalid_field(field, "must be a positive integer")),
    }
}

fn split_frontmatter(content: &str) -> Result<(&str, &str), AgentSpecError> {
    let mut lines = content.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Err(AgentSpecError::new(
            SpecErrorKind::MissingFrontmatterDelimiter,
            None,
            "the first line must be ---",
        ));
    };
    if first.trim() != "---" {
        return Err(AgentSpecError::new(
            SpecErrorKind::MissingFrontmatterDelimiter,
            None,
            "the first line must be ---",
        ));
    }

    let frontmatter_start = first.len();
    let mut line_start = frontmatter_start;
    for line in lines {
        if line.trim() == "---" {
            let frontmatter = &content[frontmatter_start..line_start];
            let instructions = &content[line_start + line.len()..];
            return Ok((frontmatter, instructions));
        }
        line_start += line.len();
    }
    Err(AgentSpecError::new(
        SpecErrorKind::MissingClosingFrontmatterDelimiter,
        None,
        "frontmatter must end with ---",
    ))
}

fn parse_frontmatter(source: &str) -> Result<Map<String, Value>, AgentSpecError> {
    let source = yaml_serde::from_str::<YamlValue>(source).map_err(|error| {
        AgentSpecError::new(SpecErrorKind::InvalidYaml, None, error.to_string())
    })?;
    let mapping = match source {
        YamlValue::Null => return Ok(Map::new()),
        YamlValue::Mapping(mapping) => mapping,
        YamlValue::Bool(_)
        | YamlValue::Number(_)
        | YamlValue::String(_)
        | YamlValue::Sequence(_)
        | YamlValue::Tagged(_) => {
            return Err(AgentSpecError::new(
                SpecErrorKind::ExpectedFrontmatterObject,
                None,
                "frontmatter must be an object",
            ));
        }
    };

    let mut output = Map::new();
    for (key, value) in mapping {
        let YamlValue::String(key) = key else {
            return Err(AgentSpecError::new(
                SpecErrorKind::ExpectedFrontmatterObject,
                None,
                "frontmatter keys must be strings",
            ));
        };
        if key == "<<" {
            return Err(AgentSpecError::new(
                SpecErrorKind::InvalidField,
                Some(&key),
                "merge keys are not supported",
            ));
        }
        let value = yaml_to_json(value).map_err(|detail| {
            AgentSpecError::new(SpecErrorKind::InvalidField, Some(&key), detail)
        })?;
        output.insert(key, value);
    }
    Ok(output)
}

fn yaml_to_json(value: YamlValue) -> Result<Value, &'static str> {
    match value {
        YamlValue::Null => Ok(Value::Null),
        YamlValue::Bool(value) => Ok(Value::Bool(value)),
        YamlValue::Number(value) => yaml_number_to_json(&value),
        YamlValue::String(value) => Ok(Value::String(value)),
        YamlValue::Sequence(values) => {
            let mut output = Vec::with_capacity(values.len());
            for value in values {
                output.push(yaml_to_json(value)?);
            }
            Ok(Value::Array(output))
        }
        YamlValue::Mapping(values) => {
            let mut output = Map::new();
            for (key, value) in values {
                let YamlValue::String(key) = key else {
                    return Err("object keys must be strings");
                };
                if key == "<<" {
                    return Err("merge keys are not supported");
                }
                output.insert(key, yaml_to_json(value)?);
            }
            Ok(Value::Object(output))
        }
        YamlValue::Tagged(_) => Err("tagged YAML values are not supported"),
    }
}

fn yaml_number_to_json(value: &yaml_serde::Number) -> Result<Value, &'static str> {
    if let Some(value) = value.as_i64() {
        return Ok(Value::Number(Number::from(value)));
    }
    if let Some(value) = value.as_u64() {
        return Ok(Value::Number(Number::from(value)));
    }
    let Some(value) = value.as_f64() else {
        return Err("number is outside the JSON numeric domain");
    };
    if !value.is_finite() {
        return Err("numbers must be finite");
    }
    let Some(value) = Number::from_f64(value) else {
        return Err("number is outside the JSON numeric domain");
    };
    Ok(Value::Number(value))
}

fn resolve_agent_path(path: &Path) -> Result<(std::path::PathBuf, String), AgentSpecError> {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.file_type().is_dir()
    {
        let slug = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                AgentSpecError::new(
                    SpecErrorKind::InvalidSlug,
                    None,
                    "the agent directory must have a UTF-8 name",
                )
                .with_path(path)
            })?
            .to_owned();
        return Ok((path.join("AGENT.md"), slug));
    }
    if path.file_name().and_then(|name| name.to_str()) == Some("AGENT.md") {
        let slug = path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                AgentSpecError::new(
                    SpecErrorKind::InvalidSlug,
                    None,
                    "AGENT.md must live inside a named agent directory",
                )
                .with_path(path)
            })?
            .to_owned();
        return Ok((path.to_path_buf(), slug));
    }
    let slug = slug_from_path(path)
        .map_err(|error| error.with_path(path))?
        .to_owned();
    Ok((path.to_path_buf(), slug))
}

fn slug_from_path(path: &Path) -> Result<&str, AgentSpecError> {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return Err(AgentSpecError::new(
            SpecErrorKind::InvalidSlug,
            None,
            "the filename must have a UTF-8 stem",
        ));
    };
    Ok(stem)
}

fn validate_slug(slug: &str) -> Result<String, AgentSpecError> {
    if slug.is_empty() {
        return Err(AgentSpecError::new(
            SpecErrorKind::InvalidSlug,
            None,
            "the slug must match [a-z0-9_-]+",
        ));
    }
    for byte in slug.bytes() {
        let valid =
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-';
        if !valid {
            return Err(AgentSpecError::new(
                SpecErrorKind::InvalidSlug,
                None,
                "the slug must match [a-z0-9_-]+",
            ));
        }
    }
    Ok(slug.to_owned())
}
