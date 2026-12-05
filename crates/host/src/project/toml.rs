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
///
/// Returns `Ok(None)` when the line does not start with `[`, `Ok(Some(..))` on
/// a well-formed header, and `Err(..)` on malformed bracket syntax such as
/// `[[models]` or `[vm`.
pub(crate) fn parse_table_header(
    line: &str,
    line_number: usize,
) -> Result<Option<TableHeader<'_>>, String> {
    if !line.starts_with('[') {
        return Ok(None);
    }
    if let Some(rest) = line.strip_prefix("[[") {
        let Some(inner) = rest.strip_suffix("]]") else {
            return Err(format!(
                "line {line_number}: malformed table header {line:?}"
            ));
        };
        let trimmed = inner.trim();
        if trimmed.is_empty() || trimmed.contains(['[', ']']) {
            return Err(format!(
                "line {line_number}: malformed table header {line:?}"
            ));
        }
        return Ok(Some(TableHeader::ArrayTable(trimmed)));
    }
    let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(format!(
            "line {line_number}: malformed table header {line:?}"
        ));
    };
    let trimmed = inner.trim();
    if trimmed.is_empty() || trimmed.contains(['[', ']']) {
        return Err(format!(
            "line {line_number}: malformed table header {line:?}"
        ));
    }
    Ok(Some(TableHeader::Table(trimmed)))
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

fn unescape_basic_string(inner: &str) -> Result<String, String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Err("unescaped quote inside basic string".to_owned()),
            '\\' => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('b') => out.push('\u{0008}'),
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('f') => out.push('\u{000C}'),
                Some('r') => out.push('\r'),
                Some('u') => out.push(parse_unicode_escape(&mut chars, 4)?),
                Some('U') => out.push(parse_unicode_escape(&mut chars, 8)?),
                Some(other) => return Err(format!("invalid escape sequence '\\{other}'")),
                None => return Err("unterminated escape sequence".to_owned()),
            },
            '\u{0000}'..='\u{0008}' | '\u{000A}'..='\u{001F}' | '\u{007F}' => {
                return Err("unescaped control character in basic string".to_owned());
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

fn parse_unicode_escape(chars: &mut std::str::Chars<'_>, digits: usize) -> Result<char, String> {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        let Some(ch) = chars.next() else {
            return Err("incomplete unicode escape".to_owned());
        };
        hex.push(ch);
    }
    let code =
        u32::from_str_radix(&hex, 16).map_err(|_| format!("invalid unicode escape '{hex}'"))?;
    char::from_u32(code).ok_or_else(|| format!("invalid unicode scalar U+{code:04X}"))
}

/// Parses a TOML quoted string (`"..."` or `'...'`).
pub(crate) fn parse_string(raw: &str, line_number: usize) -> Result<String, String> {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        return unescape_basic_string(&raw[1..raw.len() - 1])
            .map_err(|error| format!("line {line_number}: invalid quoted string: {error}"));
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        if inner.contains('\'') {
            return Err(format!(
                "line {line_number}: unexpected quote inside single-quoted string"
            ));
        }
        return Ok(inner.to_owned());
    }
    Err(format!("line {line_number}: expected quoted string"))
}

/// Parses either a quoted string or a bare non-empty scalar token (e.g. `true`).
pub(crate) fn parse_scalar(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("value is empty".to_owned());
    }
    if raw.starts_with('"') || raw.ends_with('"') {
        if raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
            return Err("unterminated double-quoted value".to_owned());
        }
        return unescape_basic_string(&raw[1..raw.len() - 1])
            .map_err(|error| format!("invalid quoted value: {error}"));
    }
    if raw.starts_with('\'') || raw.ends_with('\'') {
        let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) else {
            return Err("unterminated single-quoted value".to_owned());
        };
        if inner.contains('\'') {
            return Err("unexpected quote inside single-quoted value".to_owned());
        }
        return Ok(inner.to_owned());
    }
    if raw.chars().any(char::is_whitespace) {
        return Err(format!("unexpected trailing tokens in value {raw:?}"));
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
    if key.starts_with('"') || key.ends_with('"') || key.starts_with('\'') || key.ends_with('\'') {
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
                if trimmed.is_empty() {
                    return Err(format!(
                        "line {line_number}: unexpected empty element in {field}"
                    ));
                }
                items.push(parse_string(trimmed, line_number)?);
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

fn clean_toml_uint(raw: &str, line_number: usize, field: &str) -> Result<String, String> {
    if raw.is_empty() || raw.starts_with('_') || raw.ends_with('_') || raw.contains("__") {
        return Err(format!("line {line_number}: invalid integer for {field}"));
    }
    if !raw.bytes().all(|b| b.is_ascii_digit() || b == b'_') {
        return Err(format!("line {line_number}: invalid integer for {field}"));
    }
    Ok(raw.chars().filter(|ch| *ch != '_').collect())
}

/// Parses an unsigned TOML integer allowing `_` digit separators.
pub(crate) fn parse_u64(raw: &str, line_number: usize, field: &str) -> Result<u64, String> {
    clean_toml_uint(raw, line_number, field)?
        .parse::<u64>()
        .map_err(|_| format!("line {line_number}: invalid integer for {field}"))
}

/// Parses a `usize` TOML integer allowing `_` digit separators.
pub(crate) fn parse_usize(raw: &str, line_number: usize, field: &str) -> Result<usize, String> {
    clean_toml_uint(raw, line_number, field)?
        .parse::<usize>()
        .map_err(|_| format!("line {line_number}: invalid integer for {field}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_lexer_rejects_malformed_strings_arrays_headers_and_ints() {
        assert!(parse_table_header("[[models]", 1).is_err());
        assert!(parse_table_header("[vm", 1).is_err());
        assert_eq!(
            parse_table_header("[[models]]", 1).unwrap(),
            Some(TableHeader::ArrayTable("models"))
        );
        assert_eq!(parse_string("\"a\tb\"", 1).unwrap(), "a\tb");
        assert!(parse_string("'a' 'b'", 1).is_err());
        assert!(parse_scalar("\"unterminated").is_err());
        assert!(parse_scalar("\"a\" trailing").is_err());
        assert!(parse_string_array("[,]", 1, "x").is_err());
        assert!(parse_string_array("[\"a\", , \"b\"]", 1, "x").is_err());
        assert_eq!(
            parse_string_array("[\"a\",]", 1, "x").unwrap(),
            vec!["a".to_owned()]
        );
        assert!(parse_u64("_10", 1, "x").is_err());
        assert!(parse_u64("10_", 1, "x").is_err());
        assert!(parse_u64("1__0", 1, "x").is_err());
        assert_eq!(parse_u64("1_000", 1, "x").unwrap(), 1000);
    }
}
