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
                .filter(|c| chars.next().is_none() && matches!(c, 's' | 'r' | 'a'))
                .ok_or_else(|| SessionError::MalformedTemplate(full_template.to_owned()))?;
            (&inner[..bang], Some(conv), &inner[colon + 1..])
        }
        (Some(bang), None) => {
            let conv_str = &inner[bang + 1..];
            let mut chars = conv_str.chars();
            let conv = chars
                .next()
                .filter(|c| chars.next().is_none() && matches!(c, 's' | 'r' | 'a'))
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
    if field.is_empty() {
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
    if root.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SessionError::MissingField(field.to_owned()));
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
            if !key.is_empty()
                && key.bytes().all(|b| b.is_ascii_digit())
                && let Ok(index) = key.parse::<usize>()
            {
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
    explicit_fill: bool,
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
        explicit_fill: false,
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
        spec.explicit_fill = true;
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
        if i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
            spec.zero_pad = true;
            i += 1;
        } else if spec.align.is_none() {
            spec.zero_pad = true;
            spec.width = Some(0);
            i += 1;
        }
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
    let fill = if spec.zero_pad && !spec.explicit_fill {
        '0'
    } else {
        spec.fill
    };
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

fn pad_signed_number(sign: &str, body: &str, spec: SimpleFormatSpec) -> String {
    let effective_fill = if spec.zero_pad && !spec.explicit_fill {
        '0'
    } else {
        spec.fill
    };
    if (spec.zero_pad && spec.align.is_none()) || spec.align == Some('=') {
        let total = spec.width.unwrap_or(0);
        let pad = total.saturating_sub(sign.len() + body.chars().count());
        let fill: String = std::iter::repeat_n(effective_fill, pad).collect();
        return format!("{sign}{fill}{body}");
    }
    pad_text(&format!("{sign}{body}"), spec, '>')
}

fn format_string_spec(
    field: &str,
    mut text: String,
    spec: SimpleFormatSpec,
) -> Result<String, SessionError> {
    if !matches!(spec.kind, None | Some('s'))
        || spec.sign.is_some()
        || spec.zero_pad
        || spec.align == Some('=')
    {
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
    if matches!(spec.kind, Some('f' | 'F' | 'g' | 'G' | 'e' | 'E')) {
        return format_float_spec(field, value as f64, spec, None);
    }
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
    Ok(pad_signed_number(sign, &digits, spec))
}

fn format_general_float(magnitude: f64, precision: usize, uppercase: bool) -> String {
    let p = precision.max(1);
    if magnitude == 0.0 {
        return "0".to_owned();
    }
    let exp = magnitude.log10().floor() as i32;
    let sig_digits = p as i32;
    if exp < -4 || exp >= sig_digits {
        let formatted = format_scientific_float(magnitude, p - 1, uppercase);
        if let Some((mantissa, exponent)) = formatted.split_once(if uppercase { 'E' } else { 'e' })
        {
            let trimmed = trim_trailing_zeros(mantissa);
            let marker = if uppercase { 'E' } else { 'e' };
            format!("{trimmed}{marker}{exponent}")
        } else {
            formatted
        }
    } else {
        let frac = (sig_digits - 1 - exp).max(0) as usize;
        trim_trailing_zeros(&format!("{magnitude:.frac$}"))
    }
}

fn format_scientific_float(magnitude: f64, precision: usize, uppercase: bool) -> String {
    let raw = if uppercase {
        format!("{magnitude:.precision$E}")
    } else {
        format!("{magnitude:.precision$e}")
    };
    let marker = if uppercase { 'E' } else { 'e' };
    if let Some((mantissa, exp_str)) = raw.split_once(marker)
        && let Ok(exp) = exp_str.parse::<i32>()
    {
        return format!("{mantissa}{marker}{exp:+03}");
    }
    raw
}

fn trim_trailing_zeros(text: &str) -> String {
    if !text.contains('.') {
        return text.to_owned();
    }
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_owned()
}

fn format_float_spec(
    field: &str,
    value: f64,
    spec: SimpleFormatSpec,
    raw_literal: Option<&str>,
) -> Result<String, SessionError> {
    let negative = value.is_sign_negative();
    let magnitude = value.abs();
    let prec = spec.precision.unwrap_or(6);
    let body = match spec.kind {
        None => {
            if let Some(p) = spec.precision {
                format_general_float(magnitude, p, false)
            } else if let Some(raw) = raw_literal {
                raw.strip_prefix('-').unwrap_or(raw).to_owned()
            } else {
                let rendered = magnitude.to_string();
                if !rendered.contains('.')
                    && !rendered.contains(['e', 'E'])
                    && magnitude.is_finite()
                {
                    format!("{rendered}.0")
                } else {
                    rendered
                }
            }
        }
        Some('f' | 'F') => format!("{magnitude:.prec$}"),
        Some('g') => format_general_float(magnitude, prec, false),
        Some('G') => format_general_float(magnitude, prec, true),
        Some('e') => format_scientific_float(magnitude, prec, false),
        Some('E') => format_scientific_float(magnitude, prec, true),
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
    Ok(pad_signed_number(sign, &body, spec))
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
                        let raw_literal = number.to_string();
                        format_float_spec(field, v, spec, Some(&raw_literal))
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn event_with_payload(payload: Value) -> Event {
        Event {
            id: "evt-1".to_owned(),
            event_type: "custom.test".to_owned(),
            source: "test".to_owned(),
            payload: payload.as_object().cloned().unwrap(),
            idempotency_key: None,
            caused_by: None,
            session_id: None,
            timestamp_ms: 0,
            turn_id: None,
            run_id: None,
            cursor: Some(1),
        }
    }

    #[test]
    fn template_matches_python_numeric_and_alignment_edge_cases() {
        let event = event_with_payload(json!({
            "n": 7,
            "x": 3.5,
            "neg": -3.5,
            "whole": 1.0,
            "big": 123.456,
            "word": "hi",
            "items": ["a", "b"],
            "0": ["zero"],
        }));
        assert_eq!(render_event_template("{n:.2f}", &event).unwrap(), "7.00");
        assert_eq!(
            render_event_template("{x:08.2f}", &event).unwrap(),
            "00003.50"
        );
        assert_eq!(
            render_event_template("{neg:08.2f}", &event).unwrap(),
            "-0003.50"
        );
        assert_eq!(
            render_event_template("{neg:*=8.2f}", &event).unwrap(),
            "-***3.50"
        );
        assert_eq!(render_event_template("{n:<05d}", &event).unwrap(), "70000");
        assert_eq!(render_event_template("{n: <05d}", &event).unwrap(), "7    ");
        assert_eq!(render_event_template("{word:>0}", &event).unwrap(), "hi");
        assert_eq!(render_event_template("{whole}", &event).unwrap(), "1.0");
        assert_eq!(
            render_event_template("{big:.2}", &event).unwrap(),
            "1.2e+02"
        );
        assert!(matches!(
            render_event_template("{word:=5}", &event),
            Err(SessionError::InvalidFormat(_))
        ));
        assert!(matches!(
            render_event_template("{items[+1]}", &event),
            Err(SessionError::InvalidField(_))
        ));
        assert!(matches!(
            render_event_template("{0[0]}", &event),
            Err(SessionError::MissingField(_))
        ));
        assert!(matches!(
            render_event_template("{missing!x}", &event),
            Err(SessionError::MalformedTemplate(_))
        ));
    }
}
