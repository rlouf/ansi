//! Loads workspace-level configuration sections from `ansi.toml`: optional
//! `[http]` ingress/SSE bridge settings.
//!
//! Model profiles (`[[models]]` and `[models.headers]`) remain owned by
//! `model.rs`; each parser ignores sections belonging to the other so one
//! `ansi.toml` stays clean and self-contained.

use std::fs;
use std::path::Path;

const PROJECT_CONFIG_FILE: &str = "ansi.toml";

/// Default maximum HTTP request body size (`2 MiB`).
pub const DEFAULT_HTTP_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Default per-request HTTP timeout (`15s`).
pub const DEFAULT_HTTP_REQUEST_TIMEOUT_MS: u64 = 15_000;

/// Optional `[http]` bridge settings in `ansi.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpConfig {
    /// Socket address to bind (for example `"127.0.0.1:8787"`).
    pub bind: String,
    /// Optional environment variable holding the bearer token for `/events/*`
    /// and `/consumers/*` routes.
    pub token_env: Option<String>,
    /// Maximum allowed HTTP request body size in bytes.
    pub max_body_bytes: usize,
    /// Per-request read/proxy timeout in milliseconds.
    pub request_timeout_ms: u64,
}

impl HttpConfig {
    /// Creates an [`HttpConfig`] with default body limit and timeout.
    pub fn new(bind: impl Into<String>) -> Self {
        Self {
            bind: bind.into(),
            token_env: None,
            max_body_bytes: DEFAULT_HTTP_MAX_BODY_BYTES,
            request_timeout_ms: DEFAULT_HTTP_REQUEST_TIMEOUT_MS,
        }
    }
}

/// Workspace-level runtime configuration read from `<project_root>/ansi.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectConfig {
    /// Optional HTTP/SSE and plugin webhook listener settings.
    pub http: Option<HttpConfig>,
}

impl ProjectConfig {
    /// Loads `<project_root>/ansi.toml` when present, returning defaults when
    /// the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error if the file cannot be read or contains
    /// malformed `[http]` entries.
    pub fn load(project_root: &Path) -> Result<Self, String> {
        let path = project_root.join(PROJECT_CONFIG_FILE);
        let source = match fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(format!("cannot read '{}': {error}", path.display()));
            }
        };
        parse_project_config(&source).map_err(|error| format!("{}: {error}", path.display()))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Section {
    Other,
    Http,
}

#[derive(Default)]
struct RawHttp {
    bind: Option<String>,
    token_env: Option<String>,
    max_body_bytes: Option<usize>,
    request_timeout_ms: Option<u64>,
}

pub(crate) fn parse_project_config(source: &str) -> Result<ProjectConfig, String> {
    let mut http: Option<RawHttp> = None;
    let mut section = Section::Other;

    for (index, source_line) in source.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(source_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(next_section) = parse_section_header(line) {
            if next_section == Section::Http && http.is_none() {
                http = Some(RawHttp::default());
            }
            section = next_section;
            continue;
        }

        if section != Section::Http {
            continue;
        }
        let Some(cfg) = http.as_mut() else {
            continue;
        };
        let (key, raw_value) = split_key_value(line, line_number)?;
        match key {
            "bind" => {
                let value = parse_string(raw_value, line_number)?;
                if value.trim().is_empty() {
                    return Err(format!("line {line_number}: http.bind must be non-empty"));
                }
                cfg.bind = Some(value);
            }
            "token_env" => {
                let value = parse_string(raw_value, line_number)?;
                if value.trim().is_empty() {
                    return Err(format!(
                        "line {line_number}: http.token_env must be non-empty"
                    ));
                }
                cfg.token_env = Some(value);
            }
            "max_body_bytes" => {
                let parsed = parse_usize(raw_value, line_number, "http.max_body_bytes")?;
                if parsed == 0 {
                    return Err(format!(
                        "line {line_number}: http.max_body_bytes must be positive"
                    ));
                }
                cfg.max_body_bytes = Some(parsed);
            }
            "request_timeout_ms" => {
                let parsed = parse_u64(raw_value, line_number, "http.request_timeout_ms")?;
                if parsed == 0 {
                    return Err(format!(
                        "line {line_number}: http.request_timeout_ms must be positive"
                    ));
                }
                cfg.request_timeout_ms = Some(parsed);
            }
            unknown => {
                return Err(format!(
                    "line {line_number}: unknown key {unknown:?} in [http]"
                ));
            }
        }
    }

    let compiled_http = match http {
        None => None,
        Some(raw) => {
            let bind = raw
                .bind
                .ok_or_else(|| "[http] requires a 'bind' address".to_owned())?;
            let mut config = HttpConfig::new(bind);
            config.token_env = raw.token_env;
            if let Some(max_body_bytes) = raw.max_body_bytes {
                config.max_body_bytes = max_body_bytes;
            }
            if let Some(timeout_ms) = raw.request_timeout_ms {
                config.request_timeout_ms = timeout_ms;
            }
            Some(config)
        }
    };

    Ok(ProjectConfig {
        http: compiled_http,
    })
}

fn parse_section_header(line: &str) -> Option<Section> {
    if line.starts_with("[[") && line.ends_with("]]") {
        return Some(Section::Other);
    }
    if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Some(match inner.trim() {
            "http" => Section::Http,
            _ => Section::Other,
        });
    }
    None
}

fn split_key_value(line: &str, line_number: usize) -> Result<(&str, &str), String> {
    let Some((key, value)) = line.split_once('=') else {
        return Err(format!("line {line_number}: expected 'key = value'"));
    };
    let key = key.trim();
    if key.is_empty() {
        return Err(format!("line {line_number}: empty key"));
    }
    Ok((key, value.trim()))
}

fn strip_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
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
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_string(raw: &str, line_number: usize) -> Result<String, String> {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                let Some(next) = chars.next() else {
                    return Err(format!("line {line_number}: trailing backslash in string"));
                };
                match next {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    other => {
                        return Err(format!(
                            "line {line_number}: unsupported escape '\\{other}'"
                        ));
                    }
                }
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Ok(inner.to_owned());
    }
    Err(format!("line {line_number}: expected quoted string"))
}

fn parse_usize(raw: &str, line_number: usize, field: &str) -> Result<usize, String> {
    let cleaned: String = raw.chars().filter(|ch| *ch != '_').collect();
    cleaned
        .parse::<usize>()
        .map_err(|_| format!("line {line_number}: invalid integer for {field}"))
}

fn parse_u64(raw: &str, line_number: usize, field: &str) -> Result<u64, String> {
    let cleaned: String = raw.chars().filter(|ch| *ch != '_').collect();
    cleaned
        .parse::<u64>()
        .map_err(|_| format!("line {line_number}: invalid integer for {field}"))
}

#[cfg(test)]
mod tests;
