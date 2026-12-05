//! Shared TOML subset lexer used by `ansi.toml` and `~/.ansi/models.toml`
//! readers and comment-preserving upserts.

/// Parsed TOML table header (`[table]` or `[[array_table]]`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TableHeader<'a> {
    Table(&'a str),
    ArrayTable(&'a str),
}

/// Strips a trailing `# ...` comment outside single- or double-quoted strings.
pub(crate) fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (Some('"'), '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(character),
            (Some(current), character) if current == character => quote = None,
            (None, '#') => return &line[..index],
            _ => {}
        }
    }
    line
}

/// Parses a `[name]` or `[[name]]` section header from a trimmed line.
pub(crate) fn parse_table_header(line: &str) -> Option<TableHeader<'_>> {
    if let Some(inner) = line.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
        return Some(TableHeader::ArrayTable(inner.trim()));
    }
    if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Some(TableHeader::Table(inner.trim()));
    }
    None
}

/// Splits a `key = value` line, respecting quoted keys.
pub(crate) fn split_key_value<'a>(
    line: &'a str,
    line_number: usize,
    context: &str,
) -> Result<(&'a str, &'a str), String> {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (Some('"'), '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(character),
            (Some(current), character) if current == character => quote = None,
            (None, '=') => {
                let key = line[..index].trim();
                if key.is_empty() {
                    return Err(format!("line {line_number}: empty key in {context}"));
                }
                return Ok((key, line[index + 1..].trim()));
            }
            _ => {}
        }
    }
    Err(format!(
        "line {line_number}: expected 'key = value' in {context}"
    ))
}

/// Parses a TOML quoted string (`"..."` or `'...'`).
pub(crate) fn parse_string(raw: &str, line_number: usize) -> Result<String, String> {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        return serde_json::from_str(raw)
            .map_err(|error| format!("line {line_number}: invalid quoted string: {error}"));
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Ok(inner.to_owned());
    }
    Err(format!("line {line_number}: expected quoted string"))
}

/// Parses either a quoted string or a bare non-empty scalar token (e.g. `true`).
pub(crate) fn parse_scalar(raw: &str) -> Result<String, String> {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        return serde_json::from_str(raw).map_err(|error| format!("invalid quoted value: {error}"));
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Ok(inner.to_owned());
    }
    if raw.is_empty() {
        return Err("value is empty".to_owned());
    }
    Ok(raw.to_owned())
}

/// Parses a bare or quoted key name (such as a TOML header key `"x-api-key"`).
pub(crate) fn parse_key_name(
    key: &str,
    line_number: usize,
    context: &str,
) -> Result<String, String> {
    if key.is_empty() {
        return Err(format!("line {line_number}: empty key in {context}"));
    }
    if (key.starts_with('"') && key.ends_with('"'))
        || (key.starts_with('\'') && key.ends_with('\''))
    {
        let parsed = parse_string(key, line_number)?;
        if parsed.trim().is_empty() {
            return Err(format!("line {line_number}: empty key in {context}"));
        }
        return Ok(parsed);
    }
    Ok(key.to_owned())
}

/// Parses an inline TOML array of strings (`["a", 'b']`).
pub(crate) fn parse_string_array(
    raw: &str,
    line_number: usize,
    field: &str,
) -> Result<Vec<String>, String> {
    let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(format!(
            "line {line_number}: {field} must be an array of strings"
        ));
    };
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if in_double {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            current.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_double = true;
                current.push(ch);
            }
            '\'' => {
                in_single = true;
                current.push(ch);
            }
            ',' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    items.push(parse_string(trimmed, line_number)?);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if in_double || in_single {
        return Err(format!(
            "line {line_number}: unterminated string in {field}"
        ));
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        items.push(parse_string(trimmed, line_number)?);
    }
    Ok(items)
}

/// Parses an unsigned TOML integer allowing `_` digit separators.
pub(crate) fn parse_u64(raw: &str, line_number: usize, field: &str) -> Result<u64, String> {
    let cleaned: String = raw.chars().filter(|ch| *ch != '_').collect();
    cleaned
        .parse::<u64>()
        .map_err(|_| format!("line {line_number}: invalid integer for {field}"))
}

/// Parses a `usize` TOML integer allowing `_` digit separators.
pub(crate) fn parse_usize(raw: &str, line_number: usize, field: &str) -> Result<usize, String> {
    let cleaned: String = raw.chars().filter(|ch| *ch != '_').collect();
    cleaned
        .parse::<usize>()
        .map_err(|_| format!("line {line_number}: invalid integer for {field}"))
}
