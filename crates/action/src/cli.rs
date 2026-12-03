//! Deterministic mapping between [`ActionSpec`] JSON Schemas and Unix CLI flags.
//!
//! Generating command-line parsing and `--help` output straight from
//! [`ActionSpec`] eliminates per-plugin CLI code and guarantees every action
//! shares identical argument, quoting, null, and `--ansi-*` option rules.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::path::PathBuf;

use serde_json::{Map, Number, Value};

use crate::{ActionId, ActionSpec, DeliverySemantics, Effect};

/// Default interpreter path bind-mounted into every VM Bubblewrap sandbox.
pub const GUEST_INVOKE_INTERPRETER: &str = "/run/ansi-invoke";

/// Exit codes shared by `ansi-invoke` in the VM and leased host shells.
pub mod exit_code {
    /// Action succeeded.
    pub const SUCCESS: u8 = 0;
    /// Action failed or terminated with unknown remote outcome.
    pub const FAILED: u8 = 1;
    /// CLI usage error or schema validation failure.
    pub const USAGE: u8 = 2;
    /// Transport, I/O, or admission refusal.
    pub const REFUSED: u8 = 3;
    /// Action cancelled or local wait interrupted.
    pub const CANCELLED: u8 = 4;
}

/// What the user asked `ansi-invoke` to do for one command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliMode {
    /// Execute the action with parsed arguments.
    Execute,
    /// Print human- and agent-readable usage derived from [`ActionSpec`].
    Help,
    /// Print the complete machine-readable [`ActionSpec`] JSON document.
    Describe,
}

/// Parsed CLI options and JSON arguments for one action invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedCli {
    /// Requested command mode.
    pub mode: CliMode,
    /// Explicit idempotency key from `--ansi-key`.
    pub key: Option<String>,
    /// Submit without blocking for async completion (`--ansi-no-wait`).
    pub no_wait: bool,
    /// Atomic output file destination (`--ansi-output`).
    pub output: Option<PathBuf>,
    /// Allow replacing an existing `--ansi-output` file (`--ansi-force`).
    pub force: bool,
    /// Explicit JSON input source (`"-"` for stdin, or a file path) from `--ansi-input`.
    pub input_source: Option<String>,
    /// JSON object assembled from schema-derived CLI flags.
    pub arguments: Value,
}

/// Error returned when command-line arguments cannot be mapped to the schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliError {
    message: String,
}

impl CliError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

#[derive(Clone, Debug)]
struct FlagField {
    /// Canonical JSON path segments (e.g. `["payload", "success"]`).
    path: Vec<String>,
    /// Canonical CLI flag name without leading `--` (e.g. `"object-id"`, `"payload.success"`).
    cli_name: String,
    /// Raw property schema.
    schema: Value,
    /// Whether the field is listed as required in its parent schema.
    required: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ValueKind {
    String,
    Integer,
    Number,
    Boolean,
    Array,
    Object,
    Any,
}

/// Renders the tiny static `Entry::Executable` stub for an action.
///
/// Keeping stubs constant avoids 9P VFS attribute/page cache churn when
/// action schemas change across runs.
#[must_use]
pub fn render_stub(id: &ActionId, interpreter: &str) -> Vec<u8> {
    format!("#!{interpreter}\n# action: {id}\n# Run with --help or --ansi-describe for usage.\n")
        .into_bytes()
}

/// Extracts the canonical [`ActionId`] from a generated executable stub.
#[must_use]
pub fn parse_stub_action_id(bytes: &[u8]) -> Option<ActionId> {
    let text = std::str::from_utf8(bytes).ok()?;
    for line in text.lines() {
        if let Some(raw) = line.strip_prefix("# action:") {
            return raw.trim().parse().ok();
        }
    }
    None
}

/// Parses `args` against `spec.input_schema` without inserting unlisted defaults.
///
/// # Errors
///
/// Returns [`CliError`] for unknown flags, missing flag values, type
/// conversion failures, conflicting options, or untyped dotted paths.
pub fn parse_cli_args(spec: &ActionSpec, args: &[String]) -> Result<ParsedCli, CliError> {
    let fields = collect_fields(&spec.input_schema);
    let mut by_alias: BTreeMap<String, usize> = BTreeMap::new();
    for (index, field) in fields.iter().enumerate() {
        by_alias.insert(field.cli_name.clone(), index);
        let raw_dotted = field.path.join(".");
        by_alias.entry(raw_dotted).or_insert(index);
    }

    let mut mode = CliMode::Execute;
    let mut key: Option<String> = None;
    let mut no_wait = false;
    let mut output: Option<PathBuf> = None;
    let mut force = false;
    let mut input_source: Option<String> = None;
    let mut saw_action_flag = false;
    let mut root = Map::new();

    let mut i = 0;
    while i < args.len() {
        let token = &args[i];
        if token == "--ansi-help"
            || ((token == "--help" || token == "-h") && !by_alias.contains_key("help"))
        {
            mode = CliMode::Help;
            i += 1;
            continue;
        }
        if token == "--ansi-describe"
            || (token == "--describe" && !by_alias.contains_key("describe"))
        {
            mode = CliMode::Describe;
            i += 1;
            continue;
        }
        if let Some(val) = take_ansi_value(args, &mut i, "--ansi-key")? {
            if val.is_empty() {
                return Err(CliError::new("--ansi-key requires a non-empty value"));
            }
            key = Some(val);
            continue;
        }
        if let Some(val) = take_ansi_value(args, &mut i, "--ansi-output")? {
            if val.is_empty() {
                return Err(CliError::new("--ansi-output requires a non-empty path"));
            }
            output = Some(PathBuf::from(val));
            continue;
        }
        if let Some(val) = take_ansi_value(args, &mut i, "--ansi-input")? {
            if val.is_empty() {
                return Err(CliError::new(
                    "--ansi-input requires a file path or '-' for stdin",
                ));
            }
            input_source = Some(val);
            continue;
        }
        if token == "--ansi-no-wait" {
            no_wait = true;
            i += 1;
            continue;
        }
        if token == "--ansi-force" {
            force = true;
            i += 1;
            continue;
        }
        if token.starts_with("--ansi-") {
            return Err(CliError::new(format!("unknown ANSI option: {token}")));
        }

        let Some(flag_body) = token.strip_prefix("--") else {
            return Err(CliError::new(format!(
                "unexpected positional argument {token:?}; pass named --flags or --ansi-input -"
            )));
        };

        // Support explicit null syntax: `--field:null`
        if let Some(null_target) = flag_body.strip_suffix(":null") {
            let normalized = normalize_cli_name(null_target);
            let &index = by_alias
                .get(&normalized)
                .ok_or_else(|| CliError::new(format!("unknown option --{null_target}")))?;
            let field = &fields[index];
            if !schema_allows_null(&field.schema) {
                return Err(CliError::new(format!(
                    "--{} does not accept null",
                    field.cli_name
                )));
            }
            set_nested(&mut root, &field.path, Value::Null, false)?;
            saw_action_flag = true;
            i += 1;
            continue;
        }

        let (raw_name, inline_value) = match flag_body.split_once('=') {
            Some((name, val)) => (name, Some(val)),
            None => (flag_body, None),
        };
        let normalized = normalize_cli_name(raw_name);
        let Some(&index) = by_alias.get(&normalized) else {
            if raw_name.contains('.') {
                return Err(CliError::new(format!(
                    "unknown or untyped dotted option --{raw_name}; pass JSON via --{} '{{...}}' or --ansi-input -",
                    raw_name.split('.').next().unwrap_or(raw_name)
                )));
            }
            return Err(CliError::new(format!("unknown option --{raw_name}")));
        };
        let field = &fields[index];
        let kind = primary_kind(&field.schema);

        let parsed_value = if kind == ValueKind::Boolean {
            if let Some(val) = inline_value {
                parse_bool(val, &field.cli_name)?
            } else if i + 1 < args.len() && matches!(args[i + 1].as_str(), "true" | "false") {
                i += 1;
                parse_bool(&args[i], &field.cli_name)?
            } else {
                Value::Bool(true)
            }
        } else {
            let raw_val = match inline_value {
                Some(val) => val,
                None => {
                    if i + 1 >= args.len() {
                        return Err(CliError::new(format!(
                            "--{} requires a value",
                            field.cli_name
                        )));
                    }
                    i += 1;
                    args[i].as_str()
                }
            };
            if kind == ValueKind::Array {
                let item_schema = field.schema.get("items").unwrap_or(&Value::Null);
                let item_kind = primary_kind(item_schema);
                parse_scalar_or_json(raw_val, item_kind, &field.cli_name)?
            } else {
                parse_scalar_or_json(raw_val, kind, &field.cli_name)?
            }
        };

        set_nested(
            &mut root,
            &field.path,
            parsed_value,
            kind == ValueKind::Array,
        )?;
        saw_action_flag = true;
        i += 1;
    }

    if mode != CliMode::Execute {
        return Ok(ParsedCli {
            mode,
            key: None,
            no_wait: false,
            output: None,
            force: false,
            input_source: None,
            arguments: Value::Object(Map::new()),
        });
    }
    if input_source.is_some() && saw_action_flag {
        return Err(CliError::new(
            "--ansi-input cannot be combined with individual argument flags",
        ));
    }
    if force && output.is_none() {
        return Err(CliError::new("--ansi-force requires --ansi-output"));
    }
    if no_wait && output.is_some() {
        return Err(CliError::new(
            "--ansi-no-wait cannot be combined with --ansi-output",
        ));
    }

    Ok(ParsedCli {
        mode,
        key,
        no_wait,
        output,
        force,
        input_source,
        arguments: Value::Object(root),
    })
}

/// Renders deterministic `--help` output directly from [`ActionSpec`].
#[must_use]
pub fn render_help(spec: &ActionSpec, command_path: &str) -> String {
    let fields = collect_fields(&spec.input_schema);
    let mut out = String::new();
    let _ = write!(out, "Usage: {command_path}");
    for field in &fields {
        if field.required && field.path.len() == 1 {
            let _ = write!(
                out,
                " --{} {}",
                field.cli_name,
                type_placeholder(&field.schema)
            );
        }
    }
    let _ = writeln!(out, " [OPTIONS]\n");
    if !spec.description.trim().is_empty() {
        let _ = writeln!(out, "{}\n", spec.description.trim());
    }
    if !fields.is_empty() {
        let _ = writeln!(out, "Arguments:");
        for field in &fields {
            let mut label = format!("--{} {}", field.cli_name, type_placeholder(&field.schema));
            if primary_kind(&field.schema) == ValueKind::Array {
                label.push_str(" (repeatable)");
            }
            if schema_allows_null(&field.schema) {
                label.push_str(" (nullable via :null)");
            }
            if field.required {
                label.push_str(" [required]");
            }
            let desc = field
                .schema
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            if desc.is_empty() {
                let _ = writeln!(out, "  {label}");
            } else {
                let _ = writeln!(out, "  {label:<36} {desc}");
            }
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "Action: {}", spec.id);
    if !spec.effects.is_empty() {
        let formatted: Vec<String> = spec.effects.iter().map(format_effect).collect();
        let _ = writeln!(out, "Effects: {}", formatted.join(", "));
    }
    let _ = writeln!(out, "Delivery: {}", format_delivery(spec.delivery));
    let _ = writeln!(
        out,
        "\nANSI options:\n  --ansi-key KEY         Stable idempotency key for safe recovery\n  --ansi-no-wait         Admit async invocation and print its receipt\n  --ansi-output FILE     Atomically save successful JSON output to FILE\n  --ansi-force           Allow replacing an existing --ansi-output file\n  --ansi-input FILE|-    Read complete JSON input object from FILE or stdin\n  --ansi-describe        Print the full machine-readable ActionSpec JSON\n  --ansi-help            Show this help message"
    );
    out
}

/// Serializes `spec` as pretty-printed JSON for `--ansi-describe`.
///
/// # Errors
///
/// Returns [`serde_json::Error`] if serialization fails.
pub fn render_describe(spec: &ActionSpec) -> Result<String, serde_json::Error> {
    let mut rendered = serde_json::to_string_pretty(spec)?;
    rendered.push('\n');
    Ok(rendered)
}

fn take_ansi_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<Option<String>, CliError> {
    let token = &args[*index];
    if token == flag {
        if *index + 1 >= args.len() {
            return Err(CliError::new(format!("{flag} requires a value")));
        }
        *index += 1;
        let val = args[*index].clone();
        *index += 1;
        return Ok(Some(val));
    }
    if let Some(rest) = token.strip_prefix(flag).and_then(|s| s.strip_prefix('=')) {
        *index += 1;
        return Ok(Some(rest.to_owned()));
    }
    Ok(None)
}

fn collect_fields(schema: &Value) -> Vec<FlagField> {
    let mut out = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    collect_object_fields(schema, &[], 0, &mut out, &mut seen);
    // Also surface top-level fields from discriminated `oneOf` / `anyOf` variants.
    for key in ["oneOf", "anyOf"] {
        if let Some(variants) = schema.get(key).and_then(Value::as_array) {
            for variant in variants {
                collect_object_fields(variant, &[], 0, &mut out, &mut seen);
            }
        }
    }
    out
}

fn collect_object_fields(
    schema: &Value,
    prefix: &[String],
    depth: usize,
    out: &mut Vec<FlagField>,
    seen: &mut BTreeMap<String, usize>,
) {
    if depth > 4 {
        return;
    }
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    for (name, prop_schema) in properties {
        let mut path = prefix.to_vec();
        path.push(name.clone());
        let cli_name = path
            .iter()
            .map(|seg| seg.replace('_', "-"))
            .collect::<Vec<_>>()
            .join(".");
        let is_required = required.contains(&name.as_str()) && prefix.is_empty();
        if let Some(&existing) = seen.get(&cli_name) {
            if is_required {
                out[existing].required = true;
            }
        } else {
            seen.insert(cli_name.clone(), out.len());
            out.push(FlagField {
                path: path.clone(),
                cli_name,
                schema: prop_schema.clone(),
                required: is_required,
            });
        }
        // Only expand dotted flags for statically typed nested objects.
        if primary_kind(prop_schema) == ValueKind::Object
            && prop_schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some()
        {
            collect_object_fields(prop_schema, &path, depth + 1, out, seen);
        }
    }
}

fn normalize_cli_name(raw: &str) -> String {
    raw.split('.')
        .map(|seg| seg.replace('_', "-"))
        .collect::<Vec<_>>()
        .join(".")
}

fn primary_kind(schema: &Value) -> ValueKind {
    if let Some(ty) = schema.get("type") {
        if let Some(name) = ty.as_str() {
            return kind_from_name(name);
        }
        if let Some(types) = ty.as_array() {
            for entry in types {
                if let Some(name) = entry.as_str()
                    && name != "null"
                {
                    return kind_from_name(name);
                }
            }
        }
    }
    if schema.get("const").is_some() {
        return match schema.get("const") {
            Some(Value::String(_)) => ValueKind::String,
            Some(Value::Bool(_)) => ValueKind::Boolean,
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => ValueKind::Integer,
            Some(Value::Number(_)) => ValueKind::Number,
            _ => ValueKind::Any,
        };
    }
    if schema.get("enum").is_some() {
        return ValueKind::String;
    }
    if schema.get("properties").is_some() {
        return ValueKind::Object;
    }
    if schema.get("items").is_some() {
        return ValueKind::Array;
    }
    ValueKind::Any
}

fn kind_from_name(name: &str) -> ValueKind {
    match name {
        "string" => ValueKind::String,
        "integer" => ValueKind::Integer,
        "number" => ValueKind::Number,
        "boolean" => ValueKind::Boolean,
        "array" => ValueKind::Array,
        "object" => ValueKind::Object,
        _ => ValueKind::Any,
    }
}

fn schema_allows_null(schema: &Value) -> bool {
    if let Some(ty) = schema.get("type") {
        if ty.as_str() == Some("null") {
            return true;
        }
        if let Some(arr) = ty.as_array()
            && arr.iter().any(|v| v.as_str() == Some("null"))
        {
            return true;
        }
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(arr) = schema.get(key).and_then(Value::as_array)
            && arr.iter().any(schema_allows_null)
        {
            return true;
        }
    }
    false
}

fn parse_bool(raw: &str, cli_name: &str) -> Result<Value, CliError> {
    match raw {
        "true" => Ok(Value::Bool(true)),
        "false" => Ok(Value::Bool(false)),
        other => Err(CliError::new(format!(
            "--{cli_name} expects boolean 'true' or 'false', got {other:?}"
        ))),
    }
}

fn parse_scalar_or_json(raw: &str, kind: ValueKind, cli_name: &str) -> Result<Value, CliError> {
    match kind {
        ValueKind::String => Ok(Value::String(raw.to_owned())),
        ValueKind::Integer => {
            let parsed: i64 = raw.parse().map_err(|_| {
                CliError::new(format!("--{cli_name} expects an integer, got {raw:?}"))
            })?;
            Ok(Value::Number(Number::from(parsed)))
        }
        ValueKind::Number => {
            let parsed: Number = serde_json::from_str(raw).map_err(|_| {
                CliError::new(format!("--{cli_name} expects a number, got {raw:?}"))
            })?;
            Ok(Value::Number(parsed))
        }
        ValueKind::Boolean => parse_bool(raw, cli_name),
        ValueKind::Object => {
            let val: Value = serde_json::from_str(raw).map_err(|error| {
                CliError::new(format!("--{cli_name} expects a JSON object: {error}"))
            })?;
            if !val.is_object() {
                return Err(CliError::new(format!(
                    "--{cli_name} expects a JSON object, got {raw:?}"
                )));
            }
            Ok(val)
        }
        ValueKind::Array | ValueKind::Any => {
            serde_json::from_str(raw).or_else(|_| Ok(Value::String(raw.to_owned())))
        }
    }
}

fn set_nested(
    map: &mut Map<String, Value>,
    path: &[String],
    value: Value,
    append_array: bool,
) -> Result<(), CliError> {
    let Some((first, rest)) = path.split_first() else {
        return Ok(());
    };
    if rest.is_empty() {
        if append_array {
            let entry = map
                .entry(first.clone())
                .or_insert_with(|| Value::Array(Vec::new()));
            let Some(arr) = entry.as_array_mut() else {
                return Err(CliError::new(format!(
                    "conflicting non-array value for {first}"
                )));
            };
            arr.push(value);
        } else {
            map.insert(first.clone(), value);
        }
        return Ok(());
    }
    let entry = map
        .entry(first.clone())
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(child) = entry.as_object_mut() else {
        return Err(CliError::new(format!(
            "cannot set nested field under non-object {first}"
        )));
    };
    set_nested(child, rest, value, append_array)
}

fn type_placeholder(schema: &Value) -> &'static str {
    if schema.get("enum").is_some() {
        return "ENUM";
    }
    match primary_kind(schema) {
        ValueKind::String => "STRING",
        ValueKind::Integer => "INT",
        ValueKind::Number => "NUMBER",
        ValueKind::Boolean => "[BOOL]",
        ValueKind::Array => "ITEM",
        ValueKind::Object => "JSON",
        ValueKind::Any => "VALUE",
    }
}

fn format_effect(effect: &Effect) -> String {
    format!("{:?} ({:?})", effect.kind, effect.scope).to_lowercase()
}

fn format_delivery(delivery: DeliverySemantics) -> &'static str {
    match delivery {
        DeliverySemantics::Idempotent => "idempotent",
        DeliverySemantics::IdempotentWithKey => "idempotent_with_key",
        DeliverySemantics::ConnectorDeduplicated => "connector_deduplicated",
        DeliverySemantics::AtLeastOnce => "at_least_once",
        DeliverySemantics::UnsafeToRetry => "unsafe_to_retry",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{ACTION_SPEC_VERSION, Effect};

    fn sample_spec() -> ActionSpec {
        ActionSpec {
            schema_version: ACTION_SPEC_VERSION,
            id: "demo.run".parse().unwrap(),
            description: "Demo action.".to_owned(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "limit": { "type": "integer", "minimum": 1 },
                    "cascade": { "type": "boolean" },
                    "object_id": { "type": ["string", "null"] },
                    "components": { "type": "array", "items": { "type": "string" } },
                    "typed_meta": {
                        "type": "object",
                        "properties": {
                            "success": { "type": "boolean" },
                            "retries": { "type": "integer" }
                        }
                    },
                    "payload": { "type": "object" }
                }
            }),
            output_schema: None,
            effects: vec![Effect::external_observe()],
            delivery: DeliverySemantics::IdempotentWithKey,
        }
    }

    #[test]
    fn parses_scalars_arrays_bools_nulls_and_static_dotted_fields() {
        let spec = sample_spec();
        let args: Vec<String> = [
            "--query",
            "-leading-dash",
            "--limit=10",
            "--cascade",
            "--object-id:null",
            "--components",
            "b3:aaa",
            "--components",
            "b3:bbb",
            "--typed-meta.success",
            "true",
            "--typed-meta.retries",
            "2",
            "--payload",
            "{\"raw\":\"0123\"}",
            "--ansi-key",
            "k-1",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let parsed = parse_cli_args(&spec, &args).unwrap();
        assert_eq!(parsed.mode, CliMode::Execute);
        assert_eq!(parsed.key.as_deref(), Some("k-1"));
        assert_eq!(
            parsed.arguments,
            json!({
                "query": "-leading-dash",
                "limit": 10,
                "cascade": true,
                "object_id": null,
                "components": ["b3:aaa", "b3:bbb"],
                "typed_meta": { "success": true, "retries": 2 },
                "payload": { "raw": "0123" }
            })
        );
    }

    #[test]
    fn rejects_untyped_dotted_flags_to_avoid_silent_mistyping() {
        let spec = sample_spec();
        let args = vec!["--payload.code".to_owned(), "0123".to_owned()];
        let err = parse_cli_args(&spec, &args).unwrap_err();
        assert!(err.to_string().contains("untyped dotted option"));
    }

    #[test]
    fn stub_round_trips_action_id() {
        let id: ActionId = "gmail.search_threads".parse().unwrap();
        let stub = render_stub(&id, GUEST_INVOKE_INTERPRETER);
        assert!(stub.starts_with(b"#!/run/ansi-invoke\n"));
        assert_eq!(parse_stub_action_id(&stub), Some(id));
    }
}
