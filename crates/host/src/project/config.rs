//! Loads workspace-level configuration sections from `ansi.toml`: external
//! `[[adapters]]` and optional `[webhooks]` HTTP routing.
//!
//! Model profiles (`[[models]]` and `[models.headers]`) remain owned by
//! `model.rs`; each parser ignores sections belonging to the other so one
//! `ansi.toml` stays clean and self-contained.

use std::fs;
use std::path::Path;

use ansi_adapter::{AdapterConfig, WebhookConfig};

const PROJECT_CONFIG_FILE: &str = "ansi.toml";

/// Workspace-level runtime configuration read from `<project_root>/ansi.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectConfig {
    /// Configured external `adapter-v0` executables.
    pub adapters: Vec<AdapterConfig>,
    /// Optional shared HTTP/1.1 webhook router settings.
    pub webhooks: Option<WebhookConfig>,
}

impl ProjectConfig {
    /// Loads `<project_root>/ansi.toml` when present, returning defaults when
    /// the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error if the file cannot be read or contains
    /// malformed `[[adapters]]` or `[webhooks]` entries.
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
        let mut config = parse_project_config(&source)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        for adapter in &mut config.adapters {
            if adapter.cwd.is_none() {
                adapter.cwd = Some(project_root.to_path_buf());
            }
        }
        Ok(config)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Section {
    Other,
    Adapter,
    Webhooks,
}

#[derive(Default)]
struct RawAdapter {
    id: Option<String>,
    command: Option<Vec<String>>,
    env: Vec<String>,
}

#[derive(Default)]
struct RawWebhooks {
    bind: Option<String>,
    route_prefix: Option<String>,
    max_body_bytes: Option<usize>,
    request_timeout_ms: Option<u64>,
}

pub(crate) fn parse_project_config(source: &str) -> Result<ProjectConfig, String> {
    let mut adapters: Vec<RawAdapter> = Vec::new();
    let mut current_adapter: Option<RawAdapter> = None;
    let mut webhooks: Option<RawWebhooks> = None;
    let mut section = Section::Other;

    for (index, source_line) in source.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(source_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(next_section) = parse_section_header(line) {
            if let Some(adapter) = current_adapter.take() {
                adapters.push(adapter);
            }
            match next_section {
                Section::Adapter => current_adapter = Some(RawAdapter::default()),
                Section::Webhooks => {
                    if webhooks.is_none() {
                        webhooks = Some(RawWebhooks::default());
                    }
                }
                Section::Other => {}
            }
            section = next_section;
            continue;
        }

        match section {
            Section::Other => {}
            Section::Adapter => {
                let Some(adapter) = current_adapter.as_mut() else {
                    continue;
                };
                let (key, raw_value) = split_key_value(line, line_number)?;
                match key {
                    "id" => {
                        let value = parse_string(raw_value, line_number)?;
                        if value.trim().is_empty() {
                            return Err(format!(
                                "line {line_number}: adapters.id must be non-empty"
                            ));
                        }
                        adapter.id = Some(value);
                    }
                    "command" => {
                        let list = parse_string_array(raw_value, line_number)?;
                        if list.is_empty() {
                            return Err(format!(
                                "line {line_number}: adapters.command must be non-empty"
                            ));
                        }
                        adapter.command = Some(list);
                    }
                    "env" => {
                        adapter.env = parse_string_array(raw_value, line_number)?;
                    }
                    unknown => {
                        return Err(format!(
                            "line {line_number}: unknown key {unknown:?} in [[adapters]]"
                        ));
                    }
                }
            }
            Section::Webhooks => {
                let Some(hook) = webhooks.as_mut() else {
                    continue;
                };
                let (key, raw_value) = split_key_value(line, line_number)?;
                match key {
                    "bind" => {
                        let value = parse_string(raw_value, line_number)?;
                        if value.trim().is_empty() {
                            return Err(format!(
                                "line {line_number}: webhooks.bind must be non-empty"
                            ));
                        }
                        hook.bind = Some(value);
                    }
                    "route_prefix" => {
                        let value = parse_string(raw_value, line_number)?;
                        if !value.starts_with('/') {
                            return Err(format!(
                                "line {line_number}: webhooks.route_prefix must start with '/'"
                            ));
                        }
                        hook.route_prefix = Some(value);
                    }
                    "max_body_bytes" => {
                        let parsed =
                            parse_usize(raw_value, line_number, "webhooks.max_body_bytes")?;
                        if parsed == 0 {
                            return Err(format!(
                                "line {line_number}: webhooks.max_body_bytes must be positive"
                            ));
                        }
                        hook.max_body_bytes = Some(parsed);
                    }
                    "request_timeout_ms" => {
                        let parsed =
                            parse_u64(raw_value, line_number, "webhooks.request_timeout_ms")?;
                        if parsed == 0 {
                            return Err(format!(
                                "line {line_number}: webhooks.request_timeout_ms must be positive"
                            ));
                        }
                        hook.request_timeout_ms = Some(parsed);
                    }
                    unknown => {
                        return Err(format!(
                            "line {line_number}: unknown key {unknown:?} in [webhooks]"
                        ));
                    }
                }
            }
        }
    }

    if let Some(adapter) = current_adapter {
        adapters.push(adapter);
    }

    let mut compiled_adapters = Vec::with_capacity(adapters.len());
    for (index, raw) in adapters.into_iter().enumerate() {
        let id = raw
            .id
            .ok_or_else(|| format!("adapters[{}] is missing 'id'", index + 1))?;
        let command = raw
            .command
            .ok_or_else(|| format!("adapter {id:?} is missing 'command'"))?;
        compiled_adapters.push(AdapterConfig {
            id,
            command,
            env: raw.env,
            extra_env: Default::default(),
            cwd: None,
        });
    }

    let compiled_webhooks = match webhooks {
        None => None,
        Some(raw) => {
            let bind = raw
                .bind
                .ok_or_else(|| "[webhooks] requires a 'bind' address".to_owned())?;
            let mut config = WebhookConfig::new(bind);
            if let Some(prefix) = raw.route_prefix {
                config.route_prefix = prefix;
            }
            if let Some(limit) = raw.max_body_bytes {
                config.max_body_bytes = limit;
            }
            if let Some(timeout) = raw.request_timeout_ms {
                config.request_timeout_ms = timeout;
            }
            Some(config)
        }
    };

    Ok(ProjectConfig {
        adapters: compiled_adapters,
        webhooks: compiled_webhooks,
    })
}

fn parse_section_header(line: &str) -> Option<Section> {
    if let Some(inner) = line.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
        return Some(if inner.trim() == "adapters" {
            Section::Adapter
        } else {
            Section::Other
        });
    }
    if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Some(match inner.trim() {
            "webhooks" => Section::Webhooks,
            _ => Section::Other,
        });
    }
    None
}

fn split_key_value(line: &str, line_number: usize) -> Result<(&str, &str), String> {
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
            (None, '=') => return Ok((line[..index].trim(), line[index + 1..].trim())),
            _ => {}
        }
    }
    Err(format!("line {line_number}: expected 'key = value'"))
}

fn strip_comment(line: &str) -> &str {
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

fn parse_string(raw: &str, line_number: usize) -> Result<String, String> {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        return serde_json::from_str(raw)
            .map_err(|error| format!("line {line_number}: invalid string: {error}"));
    }
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return Ok(raw[1..raw.len() - 1].to_owned());
    }
    Err(format!("line {line_number}: expected a quoted string"))
}

fn parse_string_array(raw: &str, line_number: usize) -> Result<Vec<String>, String> {
    let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(format!("line {line_number}: expected a string array"));
    };
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in trimmed.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (Some('"'), '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(character),
            (Some(current), character) if current == character => quote = None,
            (None, ',') => {
                let token = trimmed[start..index].trim();
                if !token.is_empty() {
                    items.push(parse_string(token, line_number)?);
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    let tail = trimmed[start..].trim();
    if !tail.is_empty() {
        items.push(parse_string(tail, line_number)?);
    }
    Ok(items)
}

fn parse_usize(raw: &str, line_number: usize, field: &str) -> Result<usize, String> {
    raw.replace('_', "")
        .parse::<usize>()
        .map_err(|_| format!("line {line_number}: {field} must be a non-negative integer"))
}

fn parse_u64(raw: &str, line_number: usize, field: &str) -> Result<u64, String> {
    raw.replace('_', "")
        .parse::<u64>()
        .map_err(|_| format!("line {line_number}: {field} must be a non-negative integer"))
}

#[cfg(test)]
mod tests;
