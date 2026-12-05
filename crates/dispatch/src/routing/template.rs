//! Renders a route's session template against an event using `{path}`
//! interpolation with optional `!s`/`!r`/`!a` conversions and common format
//! specifiers (`:03d`, `:x`, `:X`, `:.2f`, width/alignment).
//!
//! Session identities are derived from these templates, so a given event must
//! always render to the same text.

use ansi_journal::Event;
use serde_json::Value;

use super::SessionError;

/// Renders one event-field template for a stable runtime key.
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
    let bytes = template.as_bytes();
    let mut rendered = String::with_capacity(template.len());
    let mut pos = 0;

    while pos < bytes.len() {
        match bytes[pos] {
            b'{' => {
                if pos + 1 < bytes.len() && bytes[pos + 1] == b'{' {
                    rendered.push('{');
                    pos += 2;
                    continue;
                }
                let start = pos + 1;
                let mut depth = 1_usize;
                let mut cursor = start;
                while cursor < bytes.len() && depth > 0 {
                    match bytes[cursor] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        _ => {}
                    }
                    cursor += 1;
                }
                if depth != 0 {
                    return Err(SessionError::MalformedTemplate(template.to_owned()));
                }
                let inner = &template[start..cursor - 1];
                let (field_name, conversion, raw_spec) = split_placeholder(inner, template)?;
                let value = resolve_template_field(field_name, event)?;
                let spec = if raw_spec.contains(['{', '}']) {
                    render_template_text(raw_spec, event, nesting + 1)?
                } else {
                    raw_spec.to_owned()
                };
                rendered.push_str(&format_template_value(
                    field_name, value, conversion, &spec,
                )?);
                pos = cursor;
            }
            b'}' => {
                if pos + 1 < bytes.len() && bytes[pos + 1] == b'}' {
                    rendered.push('}');
                    pos += 2;
                    continue;
                }
                return Err(SessionError::MalformedTemplate(template.to_owned()));
            }
            _ => {
                let ch = template[pos..]
                    .chars()
                    .next()
                    .ok_or_else(|| SessionError::MalformedTemplate(template.to_owned()))?;
                rendered.push(ch);
                pos += ch.len_utf8();
            }
        }
    }
    Ok(rendered)
}

fn split_placeholder<'a>(
    inner: &'a str,
    full_template: &str,
) -> Result<(&'a str, Option<char>, &'a str), SessionError> {
    let mut bracket_depth = 0_usize;
    let mut bang_pos = None;
    let mut colon_pos = None;

    for (idx, ch) in inner.char_indices() {
        match ch {
            '[' => bracket_depth += 1,
            ']' => {
                if bracket_depth == 0 {
                    return Err(SessionError::InvalidField(inner.to_owned()));
                }
                bracket_depth -= 1;
            }
            '!' if bracket_depth == 0 && bang_pos.is_none() && colon_pos.is_none() => {
                bang_pos = Some(idx);
            }
            ':' if bracket_depth == 0 && colon_pos.is_none() => {
                colon_pos = Some(idx);
                break;
            }
            _ => {}
        }
    }
    if bracket_depth != 0 {
        return Err(SessionError::InvalidField(inner.to_owned()));
    }

    let (field_part, conversion, spec) = match (bang_pos, colon_pos) {
        (Some(bang), Some(colon)) => {
            let conv_str = &inner[bang + 1..colon];
            let mut chars = conv_str.chars();
            let conv = chars
                .next()
                .filter(|_| chars.next().is_none())
                .ok_or_else(|| SessionError::MalformedTemplate(full_template.to_owned()))?;
            (&inner[..bang], Some(conv), &inner[colon + 1..])
        }
        (Some(bang), None) => {
            let conv_str = &inner[bang + 1..];
            let mut chars = conv_str.chars();
            let conv = chars
                .next()
                .filter(|_| chars.next().is_none())
                .ok_or_else(|| SessionError::MalformedTemplate(full_template.to_owned()))?;
            (&inner[..bang], Some(conv), "")
        }
        (None, Some(colon)) => (&inner[..colon], None, &inner[colon + 1..]),
        (None, None) => (inner, None, ""),
    };
    Ok((field_part, conversion, spec))
}

enum PathSegment<'a> {
    Attr(&'a str),
    Index(&'a str),
}

fn parse_field_path(field: &str) -> Result<(&str, Vec<PathSegment<'_>>), SessionError> {
    if field.is_empty() || field.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SessionError::MissingField(field.to_owned()));
    }
    let bytes = field.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() && bytes[pos] != b'.' && bytes[pos] != b'[' {
        if bytes[pos] == b']' {
            return Err(SessionError::InvalidField(field.to_owned()));
        }
        pos += 1;
    }
    let root = &field[..pos];
    if root.is_empty() {
        return Err(SessionError::InvalidField(field.to_owned()));
    }

    let mut segments = Vec::new();
    while pos < bytes.len() {
        match bytes[pos] {
            b'.' => {
                pos += 1;
                let start = pos;
                while pos < bytes.len() && bytes[pos] != b'.' && bytes[pos] != b'[' {
                    if bytes[pos] == b']' {
                        return Err(SessionError::InvalidField(field.to_owned()));
                    }
                    pos += 1;
                }
                let attr = &field[start..pos];
                if attr.is_empty() {
                    return Err(SessionError::InvalidField(field.to_owned()));
                }
                segments.push(PathSegment::Attr(attr));
            }
            b'[' => {
                pos += 1;
                let start = pos;
                while pos < bytes.len() && bytes[pos] != b']' {
                    pos += 1;
                }
                if pos >= bytes.len() || start == pos {
                    return Err(SessionError::InvalidField(field.to_owned()));
                }
                segments.push(PathSegment::Index(&field[start..pos]));
                pos += 1;
            }
            _ => return Err(SessionError::InvalidField(field.to_owned())),
        }
    }
    Ok((root, segments))
}

enum TemplateValue {
    Json(Value),
    Event(String),
}

fn resolve_template_field(field: &str, event: &Event) -> Result<TemplateValue, SessionError> {
    let (root, segments) = parse_field_path(field)?;
    if root == "event" {
        if segments.is_empty() {
            return Ok(TemplateValue::Event(event_repr(event, false)));
        }
        let mut iter = segments.into_iter();
        let Some(PathSegment::Attr(attribute)) = iter.next() else {
            return Err(SessionError::InvalidField(field.to_owned()));
        };
        let Some(mut value) = event_attribute(event, attribute) else {
            return Err(SessionError::MissingField(field.to_owned()));
        };
        for seg in iter {
            value = step_value(field, value, seg)?;
        }
        return Ok(TemplateValue::Json(value));
    }

    let Some(mut value) = event
        .payload
        .get(root)
        .cloned()
        .or_else(|| event_attribute(event, root))
    else {
        return Err(SessionError::MissingField(field.to_owned()));
    };
    for seg in segments {
        value = step_value(field, value, seg)?;
    }
    Ok(TemplateValue::Json(value))
}

fn step_value(field: &str, value: Value, segment: PathSegment<'_>) -> Result<Value, SessionError> {
    match segment {
        PathSegment::Attr(_) => Err(SessionError::InvalidField(field.to_owned())),
        PathSegment::Index(key) => {
            if let Ok(index) = key.parse::<usize>() {
                match value {
                    Value::Array(values) => values
                        .get(index)
                        .cloned()
                        .ok_or_else(|| SessionError::MissingField(field.to_owned())),
                    Value::String(text) => text
                        .chars()
                        .nth(index)
                        .map(|ch| Value::String(ch.to_string()))
                        .ok_or_else(|| SessionError::MissingField(field.to_owned())),
                    Value::Object(values) => values
                        .get(key)
                        .cloned()
                        .ok_or_else(|| SessionError::MissingField(field.to_owned())),
                    _ => Err(SessionError::InvalidField(field.to_owned())),
                }
            } else {
                match value {
                    Value::Object(values) => values
                        .get(key)
                        .cloned()
                        .ok_or_else(|| SessionError::MissingField(field.to_owned())),
                    _ => Err(SessionError::InvalidField(field.to_owned())),
                }
            }
        }
    }
}

fn event_attribute(event: &Event, attribute: &str) -> Option<Value> {
    match attribute {
        "id" => Some(Value::String(event.id.clone())),
        "event_type" => Some(Value::String(event.event_type.clone())),
        "source" => Some(Value::String(event.source.clone())),
        "payload" => Some(Value::Object(event.payload.clone())),
        "idempotency_key" => Some(optional_string_value(&event.idempotency_key)),
        "caused_by" => Some(optional_string_value(&event.caused_by)),
        "session_id" => Some(optional_string_value(&event.session_id)),
        "run_id" => Some(optional_string_value(&event.run_id)),
        "turn_id" => Some(optional_string_value(&event.turn_id)),
        "timestamp_ms" => Some(Value::from(event.timestamp_ms)),
        "cursor" => Some(event.cursor.map(Value::from).unwrap_or(Value::Null)),
        _ => None,
    }
}

fn optional_string_value(value: &Option<String>) -> Value {
    match value {
        Some(value) => Value::String(value.clone()),
        None => Value::Null,
    }
}

#[derive(Clone, Copy, Debug)]
struct SimpleFormatSpec {
    fill: char,
    align: Option<char>,
    sign: Option<char>,
    zero_pad: bool,
    width: Option<usize>,
    precision: Option<usize>,
    kind: Option<char>,
}

fn parse_format_spec(field: &str, raw: &str) -> Result<SimpleFormatSpec, SessionError> {
    let mut spec = SimpleFormatSpec {
        fill: ' ',
        align: None,
        sign: None,
        zero_pad: false,
        width: None,
        precision: None,
        kind: None,
    };
    if raw.is_empty() {
        return Ok(spec);
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;

    if chars.len() >= 2 && matches!(chars[1], '<' | '>' | '^' | '=') {
        spec.fill = chars[0];
        spec.align = Some(chars[1]);
        i = 2;
    } else if !chars.is_empty() && matches!(chars[0], '<' | '>' | '^' | '=') {
        spec.align = Some(chars[0]);
        i = 1;
    }

    if i < chars.len() && matches!(chars[i], '+' | '-' | ' ') {
        spec.sign = Some(chars[i]);
        i += 1;
    }
    if i < chars.len() && chars[i] == '0' {
        spec.zero_pad = true;
        i += 1;
    }
    let width_start = i;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i > width_start {
        let digits: String = chars[width_start..i].iter().collect();
        spec.width = Some(
            digits
                .parse::<usize>()
                .map_err(|_| SessionError::InvalidFormat(format!("{field}:{raw}")))?,
        );
    }
    if i < chars.len() && chars[i] == '.' {
        i += 1;
        let prec_start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if i == prec_start {
            return Err(SessionError::InvalidFormat(format!("{field}:{raw}")));
        }
        let digits: String = chars[prec_start..i].iter().collect();
        spec.precision = Some(
            digits
                .parse::<usize>()
                .map_err(|_| SessionError::InvalidFormat(format!("{field}:{raw}")))?,
        );
    }
    if i < chars.len() {
        spec.kind = Some(chars[i]);
        i += 1;
    }
    if i != chars.len() {
        return Err(SessionError::InvalidFormat(format!("{field}:{raw}")));
    }
    Ok(spec)
}

fn pad_text(text: &str, spec: SimpleFormatSpec, default_align: char) -> String {
    let Some(width) = spec.width else {
        return text.to_owned();
    };
    let len = text.chars().count();
    if len >= width {
        return text.to_owned();
    }
    let pad = width - len;
    let align = spec.align.unwrap_or(default_align);
    let fill = spec.fill;
    let mut out = String::with_capacity(text.len() + pad * fill.len_utf8());
    match align {
        '<' => {
            out.push_str(text);
            for _ in 0..pad {
                out.push(fill);
            }
        }
        '^' => {
            let left = pad / 2;
            let right = pad - left;
            for _ in 0..left {
                out.push(fill);
            }
            out.push_str(text);
            for _ in 0..right {
                out.push(fill);
            }
        }
        _ => {
            for _ in 0..pad {
                out.push(fill);
            }
            out.push_str(text);
        }
    }
    out
}

fn format_string_spec(
    field: &str,
    mut text: String,
    spec: SimpleFormatSpec,
) -> Result<String, SessionError> {
    if !matches!(spec.kind, None | Some('s')) || spec.sign.is_some() || spec.zero_pad {
        return Err(SessionError::InvalidFormat(field.to_owned()));
    }
    if let Some(precision) = spec.precision {
        text = text.chars().take(precision).collect();
    }
    Ok(pad_text(&text, spec, '<'))
}

fn format_int_spec(
    field: &str,
    value: i128,
    spec: SimpleFormatSpec,
) -> Result<String, SessionError> {
    if spec.precision.is_some() {
        return Err(SessionError::InvalidFormat(field.to_owned()));
    }
    let negative = value < 0;
    let magnitude = value.unsigned_abs();
    let digits = match spec.kind {
        None | Some('d') => magnitude.to_string(),
        Some('x') => format!("{magnitude:x}"),
        Some('X') => format!("{magnitude:X}"),
        Some('o') => format!("{magnitude:o}"),
        Some('b') => format!("{magnitude:b}"),
        Some('f' | 'F') => return format_float_spec(field, value as f64, spec),
        _ => return Err(SessionError::InvalidFormat(field.to_owned())),
    };
    let sign = if negative {
        "-"
    } else if spec.sign == Some('+') {
        "+"
    } else if spec.sign == Some(' ') {
        " "
    } else {
        ""
    };
    if spec.zero_pad && spec.align.is_none() {
        let total = spec.width.unwrap_or(0);
        let pad = total.saturating_sub(sign.len() + digits.len());
        return Ok(format!("{sign}{}{digits}", "0".repeat(pad)));
    }
    if spec.align == Some('=') {
        let total = spec.width.unwrap_or(0);
        let pad = total.saturating_sub(sign.len() + digits.len());
        let fill: String = std::iter::repeat_n(spec.fill, pad).collect();
        return Ok(format!("{sign}{fill}{digits}"));
    }
    Ok(pad_text(&format!("{sign}{digits}"), spec, '>'))
}

fn format_float_spec(
    field: &str,
    value: f64,
    spec: SimpleFormatSpec,
) -> Result<String, SessionError> {
    let prec = spec.precision.unwrap_or(6);
    let body = match spec.kind {
        None => {
            if let Some(p) = spec.precision {
                format!("{value:.p$}")
            } else {
                value.to_string()
            }
        }
        Some('f' | 'F') => format!("{value:.prec$}"),
        _ => return Err(SessionError::InvalidFormat(field.to_owned())),
    };
    let with_sign = if !value.is_sign_negative() && spec.sign == Some('+') {
        format!("+{body}")
    } else if !value.is_sign_negative() && spec.sign == Some(' ') {
        format!(" {body}")
    } else {
        body
    };
    Ok(pad_text(&with_sign, spec, '>'))
}

fn format_template_value(
    field: &str,
    value: TemplateValue,
    conversion: Option<char>,
    format_spec: &str,
) -> Result<String, SessionError> {
    let spec = parse_format_spec(field, format_spec)?;
    match value {
        TemplateValue::Event(representation) => {
            if conversion.is_none() && !format_spec.is_empty() {
                return Err(SessionError::InvalidFormat(field.to_owned()));
            }
            let representation = match conversion {
                Some('a') => ascii_escape(&representation),
                None | Some('s' | 'r') => representation,
                Some(_) => return Err(SessionError::InvalidFormat(field.to_owned())),
            };
            format_string_spec(field, representation, spec)
        }
        TemplateValue::Json(value) => {
            if let Some(conversion) = conversion {
                let converted = match conversion {
                    's' => python_str(&value),
                    'r' => python_repr(&value, false),
                    'a' => python_repr(&value, true),
                    _ => return Err(SessionError::InvalidFormat(field.to_owned())),
                };
                return format_string_spec(field, converted, spec);
            }
            match value {
                Value::Null => {
                    if !format_spec.is_empty() {
                        return Err(SessionError::InvalidFormat(field.to_owned()));
                    }
                    Ok("None".to_owned())
                }
                Value::Bool(flag) => {
                    if format_spec.is_empty() {
                        Ok(if flag { "True" } else { "False" }.to_owned())
                    } else {
                        format_int_spec(field, i128::from(flag), spec)
                    }
                }
                Value::Number(number) => {
                    if let Some(v) = number.as_i64() {
                        format_int_spec(field, i128::from(v), spec)
                    } else if let Some(v) = number.as_u64() {
                        format_int_spec(field, i128::from(v), spec)
                    } else if let Some(v) = number.as_f64() {
                        format_float_spec(field, v, spec)
                    } else {
                        Err(SessionError::InvalidFormat(field.to_owned()))
                    }
                }
                Value::String(text) => format_string_spec(field, text, spec),
                Value::Array(values) => {
                    if !format_spec.is_empty() {
                        return Err(SessionError::InvalidFormat(field.to_owned()));
                    }
                    Ok(python_repr(&Value::Array(values), false))
                }
                Value::Object(values) => {
                    if !format_spec.is_empty() {
                        return Err(SessionError::InvalidFormat(field.to_owned()));
                    }
                    Ok(python_repr(&Value::Object(values), false))
                }
            }
        }
    }
}

fn python_str(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        _ => python_repr(value, false),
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
            for (idx, value) in values.iter().enumerate() {
                if idx > 0 {
                    result.push_str(", ");
                }
                result.push_str(&python_repr(value, ascii_only));
            }
            result.push(']');
            result
        }
        Value::Object(values) => {
            let mut result = String::from("{");
            for (idx, (key, value)) in values.iter().enumerate() {
                if idx > 0 {
                    result.push_str(", ");
                }
                result.push_str(&python_quote(key, ascii_only));
                result.push_str(": ");
                result.push_str(&python_repr(value, ascii_only));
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
