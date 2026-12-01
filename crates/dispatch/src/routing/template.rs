//! Renders a route's session template against an event with Python
//! format-string semantics.
//!
//! Session identities are derived from these templates, so a given event must
//! always render to the same text.

use std::ops::Deref;

use ansi_journal::Event;
use num_bigint::BigInt;
use rustpython_format::{
    CharLen, FieldName, FieldNamePart, FieldType, FormatPart, FormatSpec, FormatString,
    FromTemplate,
};
use serde_json::Value;

use super::SessionError;

/// Renders one event-field template for a stable runtime key.
///
/// The renderer uses the same field and format rules as route session keys.
pub fn render_event_template(template: &str, event: &Event) -> Result<String, SessionError> {
    render_template_text(template, event, 0)
}

fn render_template_text(
    template: &str,
    event: &Event,
    nesting: usize,
) -> Result<String, SessionError> {
    if nesting > 2 {
        return Err(SessionError::MalformedTemplate(template.to_owned()));
    }
    let format = <FormatString as FromTemplate>::from_str(template)
        .map_err(|_error| SessionError::MalformedTemplate(template.to_owned()))?;
    let mut rendered = String::new();
    for part in format.format_parts {
        match part {
            FormatPart::Literal(literal) => rendered.push_str(&literal),
            FormatPart::Field {
                field_name,
                conversion_spec,
                format_spec,
            } => {
                let value = resolve_template_field(&field_name, event)?;
                let format_spec = if format_spec.contains(['{', '}']) {
                    render_template_text(&format_spec, event, nesting + 1)?
                } else {
                    format_spec
                };
                let value =
                    format_template_value(&field_name, value, conversion_spec, &format_spec)?;
                rendered.push_str(&value);
            }
        }
    }
    Ok(rendered)
}

enum TemplateValue {
    Json(Value),
    Event(String),
}

fn resolve_template_field(field: &str, event: &Event) -> Result<TemplateValue, SessionError> {
    let field_name =
        FieldName::parse(field).map_err(|_error| SessionError::InvalidField(field.to_owned()))?;
    let FieldName { field_type, parts } = field_name;
    let root = match field_type {
        FieldType::Auto => return Err(SessionError::MissingField(field.to_owned())),
        FieldType::Index(_index) => return Err(SessionError::MissingField(field.to_owned())),
        FieldType::Keyword(keyword) => keyword,
    };
    if root == "event" {
        if parts.is_empty() {
            return Ok(TemplateValue::Event(event_repr(event, false)));
        }
        let mut parts = parts.into_iter();
        let Some(first) = parts.next() else {
            return Ok(TemplateValue::Event(event_repr(event, false)));
        };
        let FieldNamePart::Attribute(attribute) = first else {
            return Err(SessionError::InvalidField(field.to_owned()));
        };
        let Some(mut value) = event_attribute(event, &attribute) else {
            return Err(SessionError::MissingField(field.to_owned()));
        };
        for part in parts {
            value = index_template_value(field, value, part)?;
        }
        return Ok(TemplateValue::Json(value));
    }

    let Some(mut value) = event
        .payload
        .get(&root)
        .cloned()
        .or_else(|| event_attribute(event, &root))
    else {
        return Err(SessionError::MissingField(field.to_owned()));
    };
    for part in parts {
        value = index_template_value(field, value, part)?;
    }
    Ok(TemplateValue::Json(value))
}

fn event_attribute(event: &Event, attribute: &str) -> Option<Value> {
    if attribute == "id" {
        Some(Value::String(event.id.clone()))
    } else if attribute == "event_type" {
        Some(Value::String(event.event_type.clone()))
    } else if attribute == "source" {
        Some(Value::String(event.source.clone()))
    } else if attribute == "payload" {
        Some(Value::Object(event.payload.clone()))
    } else if attribute == "idempotency_key" {
        Some(optional_string_value(&event.idempotency_key))
    } else if attribute == "caused_by" {
        Some(optional_string_value(&event.caused_by))
    } else if attribute == "session_id" {
        Some(optional_string_value(&event.session_id))
    } else if attribute == "run_id" {
        Some(optional_string_value(&event.run_id))
    } else if attribute == "turn_id" {
        Some(optional_string_value(&event.turn_id))
    } else if attribute == "timestamp_ms" {
        Some(Value::from(event.timestamp_ms))
    } else if attribute == "cursor" {
        Some(event.cursor.map(Value::from).unwrap_or(Value::Null))
    } else {
        None
    }
}

fn optional_string_value(value: &Option<String>) -> Value {
    match value {
        Some(value) => Value::String(value.clone()),
        None => Value::Null,
    }
}

fn index_template_value(
    field: &str,
    value: Value,
    part: FieldNamePart,
) -> Result<Value, SessionError> {
    match part {
        FieldNamePart::Attribute(_attribute) => Err(SessionError::InvalidField(field.to_owned())),
        FieldNamePart::Index(index) => match value {
            Value::Array(values) => values
                .get(index)
                .cloned()
                .ok_or_else(|| SessionError::MissingField(field.to_owned())),
            Value::String(text) => string_character(&text, index)
                .map(|character| Value::String(character.to_string()))
                .ok_or_else(|| SessionError::MissingField(field.to_owned())),
            Value::Null => Err(SessionError::InvalidField(field.to_owned())),
            Value::Bool(_value) => Err(SessionError::InvalidField(field.to_owned())),
            Value::Number(_value) => Err(SessionError::InvalidField(field.to_owned())),
            Value::Object(_value) => Err(SessionError::InvalidField(field.to_owned())),
        },
        FieldNamePart::StringIndex(index) => match value {
            Value::Object(values) => values
                .get(&index)
                .cloned()
                .ok_or_else(|| SessionError::MissingField(field.to_owned())),
            Value::Null => Err(SessionError::InvalidField(field.to_owned())),
            Value::Bool(_value) => Err(SessionError::InvalidField(field.to_owned())),
            Value::Number(_value) => Err(SessionError::InvalidField(field.to_owned())),
            Value::String(_value) => Err(SessionError::InvalidField(field.to_owned())),
            Value::Array(_value) => Err(SessionError::InvalidField(field.to_owned())),
        },
    }
}

fn string_character(text: &str, expected_index: usize) -> Option<char> {
    for (index, character) in text.chars().enumerate() {
        if index == expected_index {
            return Some(character);
        }
    }
    None
}

fn format_template_value(
    field: &str,
    value: TemplateValue,
    conversion: Option<char>,
    format_spec: &str,
) -> Result<String, SessionError> {
    let spec = FormatSpec::parse(format_spec)
        .map_err(|error| SessionError::InvalidFormat(format!("{field}:{error:?}")))?;
    match value {
        TemplateValue::Event(representation) => {
            if conversion.is_none() && !format_spec.is_empty() {
                return Err(SessionError::InvalidFormat(field.to_owned()));
            }
            let representation = if conversion == Some('a') {
                ascii_escape(&representation)
            } else if conversion.is_none() || conversion == Some('s') || conversion == Some('r') {
                representation
            } else {
                return Err(SessionError::InvalidFormat(field.to_owned()));
            };
            spec.format_string(&TemplateString(representation))
                .map_err(|error| SessionError::InvalidFormat(format!("{field}:{error:?}")))
        }
        TemplateValue::Json(value) => {
            if let Some(conversion) = conversion {
                let converted = if conversion == 's' {
                    python_str(&value)
                } else if conversion == 'r' {
                    python_repr(&value, false)
                } else if conversion == 'a' {
                    python_repr(&value, true)
                } else {
                    return Err(SessionError::InvalidFormat(field.to_owned()));
                };
                return spec
                    .format_string(&TemplateString(converted))
                    .map_err(|error| SessionError::InvalidFormat(format!("{field}:{error:?}")));
            }
            format_json_value(field, value, spec, format_spec)
        }
    }
}

fn format_json_value(
    field: &str,
    value: Value,
    spec: FormatSpec,
    raw_spec: &str,
) -> Result<String, SessionError> {
    let result = match value {
        Value::Null => {
            if !raw_spec.is_empty() {
                return Err(SessionError::InvalidFormat(field.to_owned()));
            }
            Ok("None".to_owned())
        }
        Value::Bool(value) => spec.format_bool(value),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                spec.format_int(&BigInt::from(value))
            } else if let Some(value) = number.as_u64() {
                spec.format_int(&BigInt::from(value))
            } else if let Some(value) = number.as_f64() {
                spec.format_float(value)
            } else {
                return Err(SessionError::InvalidFormat(field.to_owned()));
            }
        }
        Value::String(value) => spec.format_string(&TemplateString(value)),
        Value::Array(values) => {
            if !raw_spec.is_empty() {
                return Err(SessionError::InvalidFormat(field.to_owned()));
            }
            Ok(python_repr(&Value::Array(values), false))
        }
        Value::Object(values) => {
            if !raw_spec.is_empty() {
                return Err(SessionError::InvalidFormat(field.to_owned()));
            }
            Ok(python_repr(&Value::Object(values), false))
        }
    };
    result.map_err(|error| SessionError::InvalidFormat(format!("{field}:{error:?}")))
}

fn python_str(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Null => python_repr(value, false),
        Value::Bool(_value) => python_repr(value, false),
        Value::Number(_value) => python_repr(value, false),
        Value::Array(_value) => python_repr(value, false),
        Value::Object(_value) => python_repr(value, false),
    }
}

fn python_repr(value: &Value, ascii_only: bool) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(value) => python_quote(value, ascii_only),
        Value::Array(values) => {
            let mut result = String::from("[");
            let mut first = true;
            for value in values {
                if !first {
                    result.push_str(", ");
                }
                result.push_str(&python_repr(value, ascii_only));
                first = false;
            }
            result.push(']');
            result
        }
        Value::Object(values) => {
            let mut result = String::from("{");
            let mut first = true;
            for (key, value) in values {
                if !first {
                    result.push_str(", ");
                }
                result.push_str(&python_quote(key, ascii_only));
                result.push_str(": ");
                result.push_str(&python_repr(value, ascii_only));
                first = false;
            }
            result.push('}');
            result
        }
    }
}

fn python_quote(text: &str, ascii_only: bool) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::new();
    result.push(quote);
    for character in text.chars() {
        if character == quote || character == '\\' {
            result.push('\\');
            result.push(character);
        } else if character == '\t' {
            result.push_str("\\t");
        } else if character == '\n' {
            result.push_str("\\n");
        } else if character == '\r' {
            result.push_str("\\r");
        } else if character.is_control() || (ascii_only && !character.is_ascii()) {
            push_python_escape(&mut result, character);
        } else {
            result.push(character);
        }
    }
    result.push(quote);
    result
}

fn push_python_escape(result: &mut String, character: char) {
    let code = u32::from(character);
    if code <= 0xff {
        result.push_str(&format!("\\x{code:02x}"));
    } else if code <= 0xffff {
        result.push_str(&format!("\\u{code:04x}"));
    } else {
        result.push_str(&format!("\\U{code:08x}"));
    }
}

fn ascii_escape(text: &str) -> String {
    let mut result = String::new();
    for character in text.chars() {
        if character.is_ascii() {
            result.push(character);
        } else {
            push_python_escape(&mut result, character);
        }
    }
    result
}

fn event_repr(event: &Event, ascii_only: bool) -> String {
    let mut result = String::from("Event(id=");
    result.push_str(&python_quote(&event.id, ascii_only));
    result.push_str(", event_type=");
    result.push_str(&python_quote(&event.event_type, ascii_only));
    result.push_str(", source=");
    result.push_str(&python_quote(&event.source, ascii_only));
    result.push_str(", payload=");
    result.push_str(&python_repr(
        &Value::Object(event.payload.clone()),
        ascii_only,
    ));
    result.push_str(", idempotency_key=");
    result.push_str(&python_repr(
        &optional_string_value(&event.idempotency_key),
        ascii_only,
    ));
    result.push_str(", caused_by=");
    result.push_str(&python_repr(
        &optional_string_value(&event.caused_by),
        ascii_only,
    ));
    result.push_str(", session_id=");
    result.push_str(&python_repr(
        &optional_string_value(&event.session_id),
        ascii_only,
    ));
    result.push_str(", timestamp_ms=");
    result.push_str(&event.timestamp_ms.to_string());
    result.push_str(", turn_id=");
    result.push_str(&python_repr(
        &optional_string_value(&event.turn_id),
        ascii_only,
    ));
    result.push_str(", run_id=");
    result.push_str(&python_repr(
        &optional_string_value(&event.run_id),
        ascii_only,
    ));
    result.push_str(", cursor=");
    let cursor = event.cursor.map(Value::from).unwrap_or(Value::Null);
    result.push_str(&python_repr(&cursor, ascii_only));
    result.push(')');
    result
}

struct TemplateString(String);

impl CharLen for TemplateString {
    fn char_len(&self) -> usize {
        let mut length = 0;
        for _character in self.0.chars() {
            length += 1;
        }
        length
    }
}

impl Deref for TemplateString {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
