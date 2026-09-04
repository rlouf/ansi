//! Turns parsed arguments into a backend call and a result into text.

use base64::Engine;
use serde_json::{Map, Value};

use crate::command::{Backend, CommandSpec, Encoding, HttpSpec, OutputSpec, ThreadSpec};
use crate::invocation::{
    BackendCall, ErrorCode, Format, Plan, PluginError, Rendered, RenderedFile,
};
use crate::manifest::placeholders;

/// Builds the backend call of a command from its argument values.
///
/// # Errors
///
/// Returns [`ErrorCode::InvalidArguments`] when a URL placeholder has no
/// value.
pub(crate) fn backend_call(
    spec: &CommandSpec,
    values: &Map<String, Value>,
) -> Result<BackendCall, PluginError> {
    match &spec.backend {
        Backend::Tool { tool, fixed } => {
            let mut input = Map::new();
            for (key, value) in fixed {
                input.insert(key.clone(), value.clone());
            }
            for (key, value) in values {
                input.insert(key.clone(), value.clone());
            }
            Ok(BackendCall::Tool {
                name: tool.clone(),
                input: Value::Object(input),
            })
        }
        Backend::Http(HttpSpec { method, url }) => {
            let mut filled = url.clone();
            for placeholder in placeholders(url) {
                let Some(value) = values.get(&placeholder) else {
                    return Err(PluginError::new(
                        ErrorCode::InvalidArguments,
                        format!("{placeholder} is required"),
                    ));
                };
                let text = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                filled = filled.replace(&format!("{{{placeholder}}}"), &encode_path(&text));
            }
            Ok(BackendCall::Http {
                method: method.clone(),
                url: filled,
            })
        }
    }
}

fn encode_path(segment: &str) -> String {
    let mut output = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        let plain = byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte);
        if plain {
            output.push(byte as char);
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

/// Renders a backend result according to the plan.
///
/// With [`Format::Json`] the structured result is printed as-is. Otherwise
/// the command's declared renderer runs, and a file renderer decodes the
/// named field into bytes for the plan's output path.
///
/// # Errors
///
/// Returns [`ErrorCode::ConnectorUnavailable`] when the result lacks a field
/// the renderer needs, and [`ErrorCode::InvalidArguments`] when a file
/// renderer runs without an output path.
///
/// # Examples
///
/// ```
/// # let source = br#"
/// # name: echo
/// # version: 1
/// # description: Echoes.
/// # server: {transport: http, url: https://example.test/mcp}
/// # auth: {kind: oauth2, provider: google, scopes: [read], accounts: single}
/// # commands:
/// #   say:
/// #     tool: say
/// #     permission: read
/// #     args:
/// #       text: {positional: 1}
/// #     output: text
/// # "#;
/// use ansi_plugin::{plan, render, Planned, ToolCatalogue, ToolSpec};
/// use serde_json::json;
///
/// let manifest = ansi_plugin::parse_manifest(source).unwrap();
/// let mut catalogue = ToolCatalogue::default();
/// catalogue.insert("say", ToolSpec { description: String::new(), input_schema: json!({}) });
/// let argv = ["say".to_owned(), "hello".to_owned()];
/// let Planned::Call(plan) = plan(&manifest, &catalogue, &argv).unwrap() else { panic!() };
/// let rendered = render(&plan, &json!("hello back")).unwrap();
/// assert_eq!(rendered.stdout, "hello back\n");
/// ```
pub fn render(plan: &Plan, result: &Value) -> Result<Rendered, PluginError> {
    match plan.format {
        Format::Json => {
            let text = serde_json::to_string_pretty(result).map_err(|error| {
                PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
            })?;
            return Ok(Rendered {
                stdout: format!("{text}\n"),
                file: None,
            });
        }
        Format::Rendered => {}
    }
    match &plan.output {
        OutputSpec::Text => Ok(Rendered {
            stdout: render_text(result)?,
            file: None,
        }),
        OutputSpec::TextField(field) => {
            let value = lookup(result, field).unwrap_or(&Value::Null);
            Ok(Rendered {
                stdout: render_text(value)?,
                file: None,
            })
        }
        OutputSpec::Table {
            columns,
            rows,
            cursor,
        } => Ok(Rendered {
            stdout: render_table(result, columns, rows, cursor.as_deref())?,
            file: None,
        }),
        OutputSpec::Thread(spec) => Ok(Rendered {
            stdout: render_thread(result, spec)?,
            file: None,
        }),
        OutputSpec::Fields(fields) => Ok(Rendered {
            stdout: render_fields(result, fields),
            file: None,
        }),
        OutputSpec::File {
            field, encoding, ..
        } => {
            let Some(path) = &plan.output_path else {
                return Err(PluginError::new(
                    ErrorCode::InvalidArguments,
                    "an output path is required",
                ));
            };
            let Some(Value::String(encoded)) = result.get(field) else {
                return Err(PluginError::new(
                    ErrorCode::ConnectorUnavailable,
                    format!("the result has no {field} field"),
                ));
            };
            let bytes = decode(encoded, *encoding)?;
            let size = bytes.len();
            Ok(Rendered {
                stdout: format!("wrote {size} bytes to {}\n", path.display()),
                file: Some(RenderedFile {
                    path: path.clone(),
                    bytes,
                }),
            })
        }
    }
}

/// Decodes with the declared alphabet first and the other second, since
/// the two are unambiguous and servers do not always document which they
/// use.
fn decode(encoded: &str, encoding: Encoding) -> Result<Vec<u8>, PluginError> {
    let trimmed = encoded.trim_end_matches('=');
    let url_safe = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed);
    let standard = base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed);
    let decoded = match encoding {
        Encoding::Base64url => url_safe.or(standard),
        Encoding::Base64 => standard.or(url_safe),
    };
    decoded.map_err(|error| {
        PluginError::new(
            ErrorCode::ConnectorUnavailable,
            format!("the result is not valid base64: {error}"),
        )
    })
}

fn render_text(result: &Value) -> Result<String, PluginError> {
    match result {
        Value::String(text) => Ok(ensure_newline(text)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
            let text = serde_json::to_string_pretty(result).map_err(|error| {
                PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
            })?;
            Ok(format!("{text}\n"))
        }
    }
}

fn ensure_newline(text: &str) -> String {
    if text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}\n")
    }
}

fn render_table(
    result: &Value,
    columns: &[String],
    rows_field: &str,
    cursor: Option<&str>,
) -> Result<String, PluginError> {
    let rows = if rows_field == "." {
        Some(result)
    } else {
        lookup(result, rows_field)
    };
    let rows = match rows {
        Some(Value::Array(rows)) => rows.clone(),
        Some(Value::Null) | None => Vec::new(),
        Some(other) => {
            return Err(PluginError::new(
                ErrorCode::ConnectorUnavailable,
                format!("{rows_field} is not a list: {other}"),
            ));
        }
    };
    let mut cells: Vec<Vec<String>> = Vec::with_capacity(rows.len() + 1);
    let mut header = Vec::with_capacity(columns.len());
    for column in columns {
        header.push(column.to_ascii_uppercase());
    }
    cells.push(header);
    for row in &rows {
        let mut line = Vec::with_capacity(columns.len());
        for column in columns {
            line.push(cell_text(lookup(row, column)));
        }
        cells.push(line);
    }
    let mut widths = vec![0; columns.len()];
    for line in &cells {
        for (index, cell) in line.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let mut output = String::new();
    for line in &cells {
        let mut rendered = String::new();
        for (index, cell) in line.iter().enumerate() {
            if index + 1 == line.len() {
                rendered.push_str(cell);
            } else {
                rendered.push_str(&format!("{cell:<width$}  ", width = widths[index]));
            }
        }
        output.push_str(rendered.trim_end());
        output.push('\n');
    }
    if rows.is_empty() {
        output.push_str("(no results)\n");
    }
    if let Some(cursor) = cursor {
        if let Some(Value::String(token)) = lookup(result, cursor) {
            output.push_str(&format!("next: --cursor {token}\n"));
        }
    }
    Ok(output)
}

fn cell_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => single_line(text),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Array(items)) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                let part = match item {
                    Value::String(text) => single_line(text),
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    Value::Object(object) => match object_name(object) {
                        Some(label) => label,
                        None => return items.len().to_string(),
                    },
                    Value::Null | Value::Array(_) => return items.len().to_string(),
                };
                parts.push(part);
            }
            parts.join(",")
        }
        Some(Value::Object(object)) => object_label(object),
    }
}

/// Shows an object by the field a person would name it by: its name,
/// email, or title; otherwise by how many fields it has.
fn object_label(object: &Map<String, Value>) -> String {
    match object_name(object) {
        Some(label) => label,
        None => object.len().to_string(),
    }
}

fn object_name(object: &Map<String, Value>) -> Option<String> {
    for field in ["name", "email", "title", "displayName"] {
        if let Some(Value::String(text)) = object.get(field) {
            return Some(single_line(text));
        }
    }
    None
}

fn single_line(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for part in text.split_whitespace() {
        if !output.is_empty() {
            output.push(' ');
        }
        output.push_str(part);
    }
    output
}

fn render_thread(result: &Value, spec: &ThreadSpec) -> Result<String, PluginError> {
    let messages = if spec.messages == "." {
        vec![result.clone()]
    } else {
        match lookup(result, &spec.messages) {
            Some(Value::Array(messages)) => messages.clone(),
            Some(Value::Null) | None => Vec::new(),
            Some(other) => {
                return Err(PluginError::new(
                    ErrorCode::ConnectorUnavailable,
                    format!("{} is not a list: {other}", spec.messages),
                ));
            }
        }
    };
    let mut output = String::new();
    let count = messages.len();
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            output.push_str("\n---\n\n");
        }
        output.push_str(&format!(
            "message {} of {count}: {}\n",
            index + 1,
            cell_text(lookup(message, &spec.id))
        ));
        output.push_str(&format!(
            "date: {}\n",
            cell_text(lookup(message, &spec.date))
        ));
        output.push_str(&format!(
            "from: {}\n",
            cell_text(lookup(message, &spec.from))
        ));
        output.push_str(&format!("to: {}\n", cell_text(lookup(message, &spec.to))));
        output.push_str(&format!(
            "subject: {}\n",
            cell_text(lookup(message, &spec.subject))
        ));
        if let Some(Value::Array(attachments)) = lookup(message, &spec.attachments) {
            for attachment in attachments {
                let name = cell_text(attachment.get("filename"));
                let id = cell_text(attachment.get("id"));
                let mime = cell_text(attachment.get("mimeType"));
                output.push_str(&format!("attachment: {name} ({mime}) id={id}\n"));
            }
        }
        output.push('\n');
        match lookup(message, &spec.body) {
            Some(Value::String(body)) => output.push_str(&ensure_newline(body.trim_end())),
            Some(_) | None => output.push_str("(no text body)\n"),
        }
    }
    if messages.is_empty() {
        output.push_str("(no messages)\n");
    }
    Ok(output)
}

fn render_fields(result: &Value, fields: &[String]) -> String {
    let mut output = String::new();
    for field in fields {
        output.push_str(&format!("{field}: {}\n", cell_text(lookup(result, field))));
    }
    output
}

fn lookup<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}
