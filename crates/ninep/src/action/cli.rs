//! Deterministic mapping between [`ActionSpec`] JSON Schemas and Unix CLI flags.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::path::PathBuf;

use serde_json::{Map, Number, Value};

use super::{ActionId, ActionSpec};

/// Default interpreter path bind-mounted into every VM Bubblewrap sandbox.
pub const GUEST_INVOKE_INTERPRETER: &str = "/run/ansi-invoke";

/// Exit codes used by `ansi-invoke` in the VM and leased host shells.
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
pub struct CliError(String);

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for CliError {}

#[derive(Clone, Debug)]
struct FlagField {
    path: Vec<String>,
    cli_name: String,
    schema: Value,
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
#[must_use]
pub fn render_stub(id: &ActionId, interpreter: &str) -> Vec<u8> {
    format!("#!{interpreter}\n# action: {id}\n# Run with --help or --ansi-describe for usage.\n")
        .into_bytes()
}

/// Extracts the canonical [`ActionId`] from a generated executable stub.
#[must_use]
pub fn parse_stub_action_id(bytes: &[u8]) -> Option<ActionId> {
    let text = std::str::from_utf8(bytes).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("# action:"))
        .and_then(|raw| raw.trim().parse().ok())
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
        by_alias.entry(field.path.join(".")).or_insert(index);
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
        if let Some(val) = take_flag_value(args, &mut i, "--ansi-key")? {
            if val.is_empty() {
                return Err(CliError("--ansi-key requires a non-empty value".into()));
            }
            key = Some(val);
            continue;
        }
        if let Some(val) = take_flag_value(args, &mut i, "--ansi-output")? {
            if val.is_empty() {
                return Err(CliError("--ansi-output requires a non-empty path".into()));
            }
            output = Some(PathBuf::from(val));
            continue;
        }
        if let Some(val) = take_flag_value(args, &mut i, "--ansi-input")? {
            if val.is_empty() {
                return Err(CliError(
                    "--ansi-input requires a file path or '-' for stdin".into(),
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
            return Err(CliError(format!("unknown ANSI option: {token}")));
        }

        let Some(flag_body) = token.strip_prefix("--") else {
            return Err(CliError(format!(
                "unexpected positional argument {token:?}; pass named --flags or --ansi-input -"
            )));
        };

        if let Some(null_target) = flag_body.strip_suffix(":null") {
            let &index = by_alias
                .get(&normalize_cli_name(null_target))
                .ok_or_else(|| CliError(format!("unknown option --{null_target}")))?;
            let field = &fields[index];
            if !schema_allows_null(&field.schema) {
                return Err(CliError(format!(
                    "--{} does not accept null",
                    field.cli_name
                )));
            }
            set_nested(&mut root, &field.path, Value::Null, false)?;
            saw_action_flag = true;
            i += 1;
            continue;
        }

        let (raw_name, inline_value) = flag_body
            .split_once('=')
            .map_or((flag_body, None), |(n, v)| (n, Some(v)));
        let Some(&index) = by_alias.get(&normalize_cli_name(raw_name)) else {
            if raw_name.contains('.') {
                return Err(CliError(format!(
                    "unknown or untyped dotted option --{raw_name}; pass JSON via --{} '{{...}}' or --ansi-input -",
                    raw_name.split('.').next().unwrap_or(raw_name)
                )));
            }
            return Err(CliError(format!("unknown option --{raw_name}")));
        };
        let field = &fields[index];
        let kind = primary_kind(&field.schema);

        let parsed_value = if kind == ValueKind::Boolean {
            if let Some(val) = inline_value {
                parse_bool(val, &field.cli_name)?
            } else if args
                .get(i + 1)
                .is_some_and(|v| matches!(v.as_str(), "true" | "false"))
            {
                i += 1;
                parse_bool(&args[i], &field.cli_name)?
            } else {
                Value::Bool(true)
            }
        } else {
            let raw_val = match inline_value {
                Some(val) => val,
                None => {
                    i += 1;
                    args.get(i)
                        .map(String::as_str)
                        .ok_or_else(|| CliError(format!("--{} requires a value", field.cli_name)))?
                }
            };
            let target_kind = if kind == ValueKind::Array {
                primary_kind(field.schema.get("items").unwrap_or(&Value::Null))
            } else {
                kind
            };
            parse_scalar_or_json(raw_val, target_kind, &field.cli_name)?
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
        return Err(CliError(
            "--ansi-input cannot be combined with individual argument flags".into(),
        ));
    }
    if force && output.is_none() {
        return Err(CliError("--ansi-force requires --ansi-output".into()));
    }
    if no_wait && output.is_some() {
        return Err(CliError(
            "--ansi-no-wait cannot be combined with --ansi-output".into(),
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
    for field in fields.iter().filter(|f| f.required && f.path.len() == 1) {
        let _ = write!(
            out,
            " --{} {}",
            field.cli_name,
            type_placeholder(&field.schema)
        );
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
    if let Some(permission) = &spec.permission {
        let _ = writeln!(out, "Permission: {permission}");
    }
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

fn take_flag_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<Option<String>, CliError> {
    let token = &args[*index];
    if token == flag {
        let val = args
            .get(*index + 1)
            .cloned()
            .ok_or_else(|| CliError(format!("{flag} requires a value")))?;
        *index += 2;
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
    let mut seen = BTreeMap::new();
    collect_object_fields(schema, &[], 0, &mut out, &mut seen);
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
        let cli_name = normalize_cli_name(&path.join("."));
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
        if let Some(types) = ty.as_array()
            && let Some(name) = types
                .iter()
                .filter_map(Value::as_str)
                .find(|&n| n != "null")
        {
            return kind_from_name(name);
        }
    }
    match schema.get("const") {
        Some(Value::String(_)) => return ValueKind::String,
        Some(Value::Bool(_)) => return ValueKind::Boolean,
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => return ValueKind::Integer,
        Some(Value::Number(_)) => return ValueKind::Number,
        _ => {}
    }
    if schema.get("enum").is_some() {
        ValueKind::String
    } else if schema.get("properties").is_some() {
        ValueKind::Object
    } else if schema.get("items").is_some() {
        ValueKind::Array
    } else {
        ValueKind::Any
    }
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
    if let Some(ty) = schema.get("type")
        && (ty.as_str() == Some("null")
            || ty
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("null"))))
    {
        return true;
    }
    ["anyOf", "oneOf"].iter().any(|key| {
        schema
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(schema_allows_null))
    })
}

fn parse_bool(raw: &str, cli_name: &str) -> Result<Value, CliError> {
    match raw {
        "true" => Ok(Value::Bool(true)),
        "false" => Ok(Value::Bool(false)),
        other => Err(CliError(format!(
            "--{cli_name} expects boolean 'true' or 'false', got {other:?}"
        ))),
    }
}

fn parse_scalar_or_json(raw: &str, kind: ValueKind, cli_name: &str) -> Result<Value, CliError> {
    match kind {
        ValueKind::String => Ok(Value::String(raw.to_owned())),
        ValueKind::Integer => raw
            .parse::<i64>()
            .map(|n| Value::Number(Number::from(n)))
            .map_err(|_| CliError(format!("--{cli_name} expects an integer, got {raw:?}"))),
        ValueKind::Number => serde_json::from_str::<Number>(raw)
            .map(Value::Number)
            .map_err(|_| CliError(format!("--{cli_name} expects a number, got {raw:?}"))),
        ValueKind::Boolean => parse_bool(raw, cli_name),
        ValueKind::Object => {
            let val: Value = serde_json::from_str(raw).map_err(|error| {
                CliError(format!("--{cli_name} expects a JSON object: {error}"))
            })?;
            if !val.is_object() {
                return Err(CliError(format!(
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
            let arr = entry
                .as_array_mut()
                .ok_or_else(|| CliError(format!("conflicting non-array value for {first}")))?;
            arr.push(value);
        } else {
            map.insert(first.clone(), value);
        }
        return Ok(());
    }
    let child = map
        .entry(first.clone())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| CliError(format!("cannot set nested field under non-object {first}")))?;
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::action::ACTION_SPEC_VERSION;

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
            command_path: None,
            permission: Some("read".to_owned()),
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
    fn rejects_untyped_dotted_flags_and_round_trips_stub() {
        let spec = sample_spec();
        let err = parse_cli_args(&spec, &["--payload.code".into(), "0123".into()]).unwrap_err();
        assert!(err.to_string().contains("untyped dotted option"));

        let id: ActionId = "gmail.search_threads".parse().unwrap();
        let stub = render_stub(&id, GUEST_INVOKE_INTERPRETER);
        assert!(stub.starts_with(b"#!/run/ansi-invoke\n"));
        assert_eq!(parse_stub_action_id(&stub), Some(id));
    }
}
