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
    /// Explicit idempotency key from `--key` / `--ansi-key`.
    pub key: Option<String>,
    /// Submit without blocking for async completion (`--no-wait` / `--ansi-no-wait`).
    pub no_wait: bool,
    /// Atomic output file destination (`-o` / `--output` / `--ansi-output`).
    pub output: Option<PathBuf>,
    /// Allow replacing an existing output file (`--force` / `--ansi-force`).
    pub force: bool,
    /// Explicit JSON input source (`"-"` for stdin, or a file path) from `--input` / `--ansi-input`.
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
    format!("#!{interpreter}\n# action: {id}\n# Run with --help or --describe for usage.\n")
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
    let by_alias = alias_map(&fields);
    let no_wait_collides = has_no_wait_collision(&by_alias, &fields);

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
        if let Some(val) = take_meta_value(
            args,
            &mut i,
            "--ansi-key",
            (!spec.synchronous && !by_alias.contains_key("key")).then_some("--key"),
            None,
        )? {
            if val.is_empty() {
                return Err(CliError(format!(
                    "{} requires a non-empty value",
                    meta_flag("key", &by_alias)
                )));
            }
            key = Some(val);
            continue;
        }
        if let Some(val) = take_meta_value(
            args,
            &mut i,
            "--ansi-output",
            (!by_alias.contains_key("output")).then_some("--output"),
            (!by_alias.contains_key("output")).then_some("-o"),
        )? {
            if val.is_empty() {
                return Err(CliError(format!(
                    "{} requires a non-empty path",
                    meta_flag("output", &by_alias)
                )));
            }
            output = Some(PathBuf::from(val));
            continue;
        }
        if let Some(val) = take_meta_value(
            args,
            &mut i,
            "--ansi-input",
            (!by_alias.contains_key("input")).then_some("--input"),
            None,
        )? {
            if val.is_empty() {
                return Err(CliError(format!(
                    "{} requires a file path or '-' for stdin",
                    meta_flag("input", &by_alias)
                )));
            }
            input_source = Some(val);
            continue;
        }
        if token == "--ansi-no-wait" || (token == "--no-wait" && !no_wait_collides) {
            no_wait = true;
            i += 1;
            continue;
        }
        if token == "--ansi-force" || (token == "--force" && !by_alias.contains_key("force")) {
            force = true;
            i += 1;
            continue;
        }
        if token.starts_with("--ansi-") {
            return Err(CliError(format!("unknown ANSI option: {token}")));
        }

        let Some(flag_body) = token.strip_prefix("--") else {
            return Err(CliError(format!(
                "unexpected positional argument {token:?}; pass named --flags or {} -",
                meta_flag("input", &by_alias)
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
        let normalized_name = normalize_cli_name(raw_name);
        let Some(&index) = by_alias.get(&normalized_name) else {
            if inline_value.is_none()
                && let Some(positive_name) = normalized_name.strip_prefix("no-")
                && let Some(&neg_index) = by_alias.get(positive_name)
                && primary_kind(&fields[neg_index].schema) == ValueKind::Boolean
            {
                set_nested(
                    &mut root,
                    &fields[neg_index].path,
                    Value::Bool(false),
                    false,
                )?;
                saw_action_flag = true;
                i += 1;
                continue;
            }
            if raw_name.contains('.') {
                return Err(CliError(format!(
                    "unknown or untyped dotted option --{raw_name}; pass JSON via --{} '{{...}}' or --ansi-input -",
                    raw_name.split('.').next().unwrap_or(raw_name)
                )));
            }
            return Err(CliError(format_unknown_option(
                raw_name,
                &normalized_name,
                &fields,
            )));
        };
        let field = &fields[index];
        let kind = primary_kind(&field.schema);

        if kind == ValueKind::Boolean {
            let parsed_value = if let Some(val) = inline_value {
                parse_bool(val, &field.cli_name)?
            } else if args
                .get(i + 1)
                .is_some_and(|v| matches!(v.as_str(), "true" | "false"))
            {
                i += 1;
                parse_bool(&args[i], &field.cli_name)?
            } else {
                Value::Bool(true)
            };
            set_nested(&mut root, &field.path, parsed_value, false)?;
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
            if kind == ValueKind::Array {
                let item_kind = primary_kind(field.schema.get("items").unwrap_or(&Value::Null));
                if raw_val.trim_start().starts_with('[')
                    && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw_val)
                {
                    if items.is_empty() {
                        set_nested_empty_array(&mut root, &field.path)?;
                    } else {
                        for item in items {
                            let checked = validate_array_item(item, item_kind, &field.cli_name)?;
                            set_nested(&mut root, &field.path, checked, true)?;
                        }
                    }
                } else {
                    let parsed_value = parse_scalar_or_json(raw_val, item_kind, &field.cli_name)?;
                    set_nested(&mut root, &field.path, parsed_value, true)?;
                }
            } else {
                let parsed_value = parse_scalar_or_json(raw_val, kind, &field.cli_name)?;
                set_nested(&mut root, &field.path, parsed_value, false)?;
            }
        }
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
    if spec.synchronous && no_wait {
        return Err(CliError(format!(
            "{} is only supported for asynchronous tools",
            if no_wait_collides {
                "--ansi-no-wait"
            } else {
                "--no-wait"
            }
        )));
    }
    if input_source.is_some() && saw_action_flag {
        return Err(CliError(format!(
            "{} cannot be combined with individual argument flags",
            meta_flag("input", &by_alias)
        )));
    }
    if force && output.is_none() {
        return Err(CliError(format!(
            "{} requires {}",
            meta_flag("force", &by_alias),
            meta_flag("output", &by_alias)
        )));
    }
    if no_wait && output.is_some() {
        return Err(CliError(format!(
            "{} cannot be combined with {}",
            if no_wait_collides {
                "--ansi-no-wait"
            } else {
                "--no-wait"
            },
            meta_flag("output", &by_alias)
        )));
    }
    if input_source.is_none()
        && let Some(required) = spec.input_schema.get("required").and_then(Value::as_array)
    {
        let missing: Vec<String> = required
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| !root.contains_key(*name))
            .map(|name| format!("--{}", normalize_cli_name(name)))
            .collect();
        if !missing.is_empty() {
            return Err(CliError(format!(
                "missing required option(s): {}",
                missing.join(", ")
            )));
        }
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

/// Renders the one-line `Usage:` synopsis for `spec` at `command_path`.
#[must_use]
pub fn render_usage(spec: &ActionSpec, command_path: &str) -> String {
    let fields = collect_fields(&spec.input_schema);
    let mut out = format!("Usage: {command_path}");
    for field in fields.iter().filter(|f| f.required && f.path.len() == 1) {
        let _ = write!(
            out,
            " --{} {}",
            field.cli_name,
            type_placeholder(&field.schema)
        );
    }
    out.push_str(" [OPTIONS]");
    out
}

/// Renders deterministic `--help` output directly from [`ActionSpec`].
#[must_use]
pub fn render_help(spec: &ActionSpec, command_path: &str) -> String {
    let fields = collect_fields(&spec.input_schema);
    let mut out = String::new();
    let _ = writeln!(out, "{}\n", render_usage(spec, command_path));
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
                .map(str::trim)
                .unwrap_or("");
            let constraints = format_schema_constraints(&field.schema);
            let detail = match (desc.is_empty(), constraints.is_empty()) {
                (true, true) => String::new(),
                (false, true) => desc.to_owned(),
                (true, false) => constraints,
                (false, false) => format!("{desc} {constraints}"),
            };
            if detail.is_empty() {
                let _ = writeln!(out, "  {label}");
            } else {
                let _ = writeln!(out, "  {label:<36} {detail}");
            }
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "Action: {}", spec.id);
    if let Some(permission) = &spec.permission {
        let _ = writeln!(out, "Permission: {permission}");
    }
    let by_alias = alias_map(&fields);
    let no_wait_collides = has_no_wait_collision(&by_alias, &fields);
    let _ = writeln!(out, "\nOptions:");
    if !spec.synchronous {
        let key_opt = format!("{} KEY", meta_flag("key", &by_alias));
        let no_wait_opt = if no_wait_collides {
            "--ansi-no-wait"
        } else {
            "--no-wait"
        };
        let _ = writeln!(
            out,
            "  {key_opt:<21} Stable idempotency key for safe recovery"
        );
        let _ = writeln!(
            out,
            "  {no_wait_opt:<21} Admit async invocation and print its receipt"
        );
    }
    let output_opt = if by_alias.contains_key("output") {
        "--ansi-output FILE"
    } else {
        "-o, --output FILE"
    };
    let force_opt = meta_flag("force", &by_alias);
    let input_opt = format!("{} FILE|-", meta_flag("input", &by_alias));
    let describe_opt = meta_flag("describe", &by_alias);
    let help_opt = if by_alias.contains_key("help") {
        "--ansi-help"
    } else {
        "-h, --help"
    };
    let _ = writeln!(
        out,
        "  {output_opt:<21} Atomically save successful JSON output to FILE"
    );
    let _ = writeln!(
        out,
        "  {force_opt:<21} Allow replacing an existing output file"
    );
    let _ = writeln!(
        out,
        "  {input_opt:<21} Read complete JSON input object from FILE or stdin"
    );
    let _ = writeln!(
        out,
        "  {describe_opt:<21} Print the full machine-readable ActionSpec JSON"
    );
    let _ = writeln!(out, "  {help_opt:<21} Show this help message");
    out
}

/// Serializes `spec` as pretty-printed JSON for `--describe`.
///
/// # Errors
///
/// Returns [`serde_json::Error`] if serialization fails.
pub fn render_describe(spec: &ActionSpec) -> Result<String, serde_json::Error> {
    let mut rendered = serde_json::to_string_pretty(spec)?;
    rendered.push('\n');
    Ok(rendered)
}

fn alias_map(fields: &[FlagField]) -> BTreeMap<String, usize> {
    let mut by_alias = BTreeMap::new();
    for (index, field) in fields.iter().enumerate() {
        by_alias.insert(field.cli_name.clone(), index);
        by_alias.entry(field.path.join(".")).or_insert(index);
    }
    by_alias
}

fn has_no_wait_collision(by_alias: &BTreeMap<String, usize>, fields: &[FlagField]) -> bool {
    by_alias.contains_key("no-wait")
        || by_alias
            .get("wait")
            .is_some_and(|&idx| primary_kind(&fields[idx].schema) == ValueKind::Boolean)
}

fn meta_flag(name: &str, by_alias: &BTreeMap<String, usize>) -> String {
    if by_alias.contains_key(name) {
        format!("--ansi-{name}")
    } else {
        format!("--{name}")
    }
}

fn take_meta_value(
    args: &[String],
    index: &mut usize,
    prefixed: &str,
    bare: Option<&str>,
    short: Option<&str>,
) -> Result<Option<String>, CliError> {
    if let Some(val) = take_flag_value(args, index, prefixed)? {
        return Ok(Some(val));
    }
    if let Some(bare_flag) = bare
        && let Some(val) = take_flag_value(args, index, bare_flag)?
    {
        return Ok(Some(val));
    }
    if let Some(short_flag) = short
        && let Some(val) = take_flag_value(args, index, short_flag)?
    {
        return Ok(Some(val));
    }
    Ok(None)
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

fn set_nested_empty_array(map: &mut Map<String, Value>, path: &[String]) -> Result<(), CliError> {
    let Some((first, rest)) = path.split_first() else {
        return Ok(());
    };
    if rest.is_empty() {
        let entry = map
            .entry(first.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        if !entry.is_array() {
            return Err(CliError(format!("conflicting non-array value for {first}")));
        }
        return Ok(());
    }
    let child = map
        .entry(first.clone())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| CliError(format!("cannot set nested field under non-object {first}")))?;
    set_nested_empty_array(child, rest)
}

fn validate_array_item(item: Value, kind: ValueKind, cli_name: &str) -> Result<Value, CliError> {
    match kind {
        ValueKind::String if item.is_string() => Ok(item),
        ValueKind::String => Err(CliError(format!(
            "--{cli_name} JSON array items must be strings"
        ))),
        ValueKind::Integer if item.as_number().is_some_and(|n| n.is_i64() || n.is_u64()) => {
            Ok(item)
        }
        ValueKind::Integer => Err(CliError(format!(
            "--{cli_name} JSON array items must be integers"
        ))),
        ValueKind::Number if item.is_number() => Ok(item),
        ValueKind::Number => Err(CliError(format!(
            "--{cli_name} JSON array items must be numbers"
        ))),
        ValueKind::Boolean if item.is_boolean() => Ok(item),
        ValueKind::Boolean => Err(CliError(format!(
            "--{cli_name} JSON array items must be booleans"
        ))),
        ValueKind::Object if item.is_object() => Ok(item),
        ValueKind::Object => Err(CliError(format!(
            "--{cli_name} JSON array items must be JSON objects"
        ))),
        ValueKind::Array | ValueKind::Any => Ok(item),
    }
}

fn format_schema_constraints(schema: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(values) = schema.get("enum").and_then(Value::as_array)
        && !values.is_empty()
    {
        let mut rendered: Vec<String> = values.iter().take(12).map(format_compact_value).collect();
        if values.len() > 12 {
            rendered.push("...".to_owned());
        }
        parts.push(format!("[values: {}]", rendered.join(", ")));
    } else if let Some(constant) = schema.get("const") {
        parts.push(format!("[value: {}]", format_compact_value(constant)));
    }
    let min = schema.get("minimum").and_then(Value::as_number);
    let exc_min = schema.get("exclusiveMinimum").and_then(Value::as_number);
    let max = schema.get("maximum").and_then(Value::as_number);
    let exc_max = schema.get("exclusiveMaximum").and_then(Value::as_number);
    match (min, exc_min, max, exc_max) {
        (Some(lo), None, Some(hi), None) => parts.push(format!("[range: {lo}..={hi}]")),
        (Some(lo), None, None, Some(hi)) => parts.push(format!("[range: {lo}..{hi}]")),
        (None, Some(lo), Some(hi), None) => parts.push(format!("[range: ({lo}..={hi}]]")),
        (None, Some(lo), None, Some(hi)) => parts.push(format!("[range: ({lo}..{hi})]")),
        (Some(lo), None, None, None) => parts.push(format!("[min: {lo}]")),
        (None, Some(lo), None, None) => parts.push(format!("[min: >{lo}]")),
        (None, None, Some(hi), None) => parts.push(format!("[max: {hi}]")),
        (None, None, None, Some(hi)) => parts.push(format!("[max: <{hi}]")),
        _ => {}
    }
    if let Some(default) = schema.get("default") {
        parts.push(format!("[default: {}]", format_compact_value(default)));
    }
    parts.join(" ")
}

fn format_compact_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn format_unknown_option(raw_name: &str, normalized: &str, fields: &[FlagField]) -> String {
    let candidates: Vec<&str> = fields.iter().map(|f| f.cli_name.as_str()).collect();
    if let Some(suggestion) = did_you_mean(normalized, &candidates) {
        return format!("unknown option --{raw_name} (did you mean --{suggestion}?)");
    }
    if candidates.is_empty() {
        return format!("unknown option --{raw_name}");
    }
    let mut shown: Vec<String> = candidates
        .iter()
        .take(10)
        .map(|name| format!("--{name}"))
        .collect();
    if candidates.len() > 10 {
        shown.push("...".to_owned());
    }
    format!(
        "unknown option --{raw_name} (valid options: {})",
        shown.join(", ")
    )
}

fn did_you_mean<'a>(unknown: &str, candidates: &[&'a str]) -> Option<&'a str> {
    if unknown.is_empty() {
        return None;
    }
    let suffix = format!("-{unknown}");
    let prefix = format!("{unknown}-");
    let affix_matches: Vec<&'a str> = candidates
        .iter()
        .copied()
        .filter(|cand| cand.ends_with(&suffix) || cand.starts_with(&prefix))
        .collect();
    if affix_matches.len() == 1 {
        return Some(affix_matches[0]);
    }
    let max_distance = if unknown.len() >= 6 { 3 } else { 2 };
    let mut best: Option<(&'a str, usize)> = None;
    for &cand in candidates {
        let dist = levenshtein(unknown, cand);
        if dist <= max_distance && best.is_none_or(|(_, best_dist)| dist < best_dist) {
            best = Some((cand, dist));
        }
    }
    best.map(|(cand, _)| cand)
}

/// Counts single-character edits for command and option suggestions.
pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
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
            synchronous: false,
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

    #[test]
    fn parses_json_array_literals_boolean_negation_and_reports_helpful_errors() {
        let mut spec = sample_spec();
        spec.input_schema["properties"]["view"] = json!({
            "type": "string",
            "enum": ["MINIMAL", "FULL"],
            "default": "MINIMAL",
            "description": "Response detail"
        });
        spec.input_schema["properties"]["limit"] = json!({
            "type": "integer",
            "minimum": 1,
            "maximum": 20,
            "description": "Max items"
        });

        // JSON array literals splice elements while preserving repeated flags and non-JSON brackets.
        let args: Vec<String> = [
            "--query",
            "rust",
            "--no-cascade",
            "--components",
            "[\"2..5\",\"b3:abc\"]",
            "--components",
            "[WIP]",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let parsed = parse_cli_args(&spec, &args).unwrap();
        assert_eq!(parsed.arguments["cascade"], json!(false));
        assert_eq!(
            parsed.arguments["components"],
            json!(["2..5", "b3:abc", "[WIP]"])
        );

        // Wrong element type inside a JSON array literal fails clearly.
        let err = parse_cli_args(
            &spec,
            &[
                "--query".into(),
                "rust".into(),
                "--components".into(),
                "[1,2]".into(),
            ],
        )
        .unwrap_err();
        assert!(err.to_string().contains("must be strings"), "{err}");

        // Fuzzy suggestions catch affix mismatches (--id -> --object-id) and typos (--qurey -> --query).
        let err = parse_cli_args(&spec, &["--id".into(), "b3:1".into()]).unwrap_err();
        assert!(
            err.to_string().contains("did you mean --object-id?"),
            "{err}"
        );

        let err = parse_cli_args(&spec, &["--qurey".into(), "hi".into()]).unwrap_err();
        assert!(err.to_string().contains("did you mean --query?"), "{err}");

        // Unrelated unknown flags list valid options.
        let err = parse_cli_args(&spec, &["--zzz-nope".into()]).unwrap_err();
        assert!(err.to_string().contains("valid options:"), "{err}");

        // Missing required options fail client-side with normalized flag names.
        let err = parse_cli_args(&spec, &["--limit".into(), "5".into()]).unwrap_err();
        assert!(
            err.to_string()
                .contains("missing required option(s): --query"),
            "{err}"
        );

        // --help renders enum values, numeric range, default, and clean bare options.
        let help = render_help(&spec, "/tools/demo/run");
        assert!(
            help.contains("Response detail [values: MINIMAL, FULL] [default: MINIMAL]"),
            "{help}"
        );
        assert!(help.contains("Max items [range: 1..=20]"), "{help}");
        assert!(help.contains("Options:"), "{help}");
        assert!(help.contains("--no-wait"), "{help}");
        assert!(help.contains("-o, --output FILE"), "{help}");
        assert!(help.contains("--key KEY"), "{help}");
        assert!(!help.contains("--ansi-"), "{help}");

        // Synchronous commands omit async-only options and reject --no-wait.
        spec.synchronous = true;
        let sync_help = render_help(&spec, "/context/compact");
        assert!(!sync_help.contains("--no-wait"), "{sync_help}");
        assert!(!sync_help.contains("--key"), "{sync_help}");
        assert!(sync_help.contains("--input"), "{sync_help}");

        let err = parse_cli_args(&spec, &["--query".into(), "hi".into(), "--no-wait".into()])
            .unwrap_err();
        assert!(err.to_string().contains("asynchronous"), "{err}");

        // Bare meta-options work on non-colliding schemas.
        spec.synchronous = false;
        let parsed = parse_cli_args(
            &spec,
            &[
                "--query".into(),
                "hi".into(),
                "--key".into(),
                "k-bare".into(),
                "-o".into(),
                "/tmp/out.json".into(),
                "--force".into(),
            ],
        )
        .unwrap();
        assert_eq!(parsed.key.as_deref(), Some("k-bare"));
        assert_eq!(parsed.output, Some(PathBuf::from("/tmp/out.json")));
        assert!(parsed.force);

        // Collision rule: schema fields named `key` or `input` win the bare flags,
        // while `--ansi-key` / `--ansi-input` remain available and appear in --help.
        let mut colliding = sample_spec();
        colliding.input_schema["properties"]["key"] = json!({"type": "string"});
        colliding.input_schema["properties"]["input"] = json!({"type": "string"});
        let colliding_help = render_help(&colliding, "/tools/kv/set");
        assert!(
            colliding_help.contains("--ansi-key KEY"),
            "{colliding_help}"
        );
        assert!(
            colliding_help.contains("--ansi-input FILE|-"),
            "{colliding_help}"
        );
        assert!(
            colliding_help.contains("-o, --output FILE"),
            "{colliding_help}"
        );
        let parsed = parse_cli_args(
            &colliding,
            &[
                "--query".into(),
                "q".into(),
                "--key".into(),
                "kv-key".into(),
                "--input".into(),
                "kv-val".into(),
                "--ansi-key".into(),
                "idem-1".into(),
                "--no-wait".into(),
            ],
        )
        .unwrap();
        assert_eq!(parsed.arguments["key"], json!("kv-key"));
        assert_eq!(parsed.arguments["input"], json!("kv-val"));
        assert_eq!(parsed.key.as_deref(), Some("idem-1"));
        assert!(parsed.no_wait);
    }
}
