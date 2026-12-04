//! Safe, atomic TOML persistence for user-global model profiles (`~/.ansi/models.toml`).
//!
//! Preserves unrelated sections, comments, and existing profiles while updating
//! or appending one `[[models]]` entry with `0600` permissions on Unix.

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::providers::ProfileDraft;
use super::{
    SectionHeader, model_config_path, parse_profiles, parse_section_header, parse_value,
    split_key_value, strip_comment,
};

/// Saves `draft` into `~/.ansi/models.toml` (creating parent directories if
/// needed) and returns the written path.
///
/// # Errors
///
/// Returns an error if `HOME` is unset, existing config cannot be read or
/// validated, or atomic persistence fails.
pub fn save_local_profile(draft: &ProfileDraft) -> Result<PathBuf, String> {
    let path = model_config_path()?;
    save_profile(&path, draft)?;
    Ok(path)
}

/// Upserts `draft` into the TOML file at `path` with atomic `0600` persistence.
///
/// If a `[[models]]` block with the same `name` already exists, it is replaced
/// in place; otherwise the new block is appended. When `draft.default` is
/// `true`, any existing `default = true` line on other `[[models]]` blocks is
/// cleared so the file remains valid.
///
/// # Errors
///
/// Returns an error if the file cannot be read, produces invalid TOML, or
/// cannot be written atomically.
pub fn save_profile(path: &Path, draft: &ProfileDraft) -> Result<(), String> {
    let existing = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    let updated = upsert_profile_toml(&existing, draft)?;
    parse_profiles(&updated).map_err(|error| {
        format!(
            "internal error: generated {} failed validation: {error}",
            path.display()
        )
    })?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|error| {
        format!(
            "could not create temporary file near {}: {error}",
            path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("could not set permissions on {}: {error}", path.display()))?;
    }
    temp.write_all(updated.as_bytes())
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    temp.as_file()
        .sync_all()
        .map_err(|error| format!("could not sync {}: {error}", path.display()))?;
    temp.persist(path)
        .map_err(|error| format!("could not persist {}: {}", path.display(), error.error))?;
    Ok(())
}

/// Renders one `[[models]]` TOML entry cleanly.
pub(crate) fn render_profile_block(draft: &ProfileDraft) -> String {
    let mut out = String::new();
    out.push_str("[[models]]\n");
    let _ = writeln!(out, "name = {}", toml_quote(&draft.name));
    let _ = writeln!(out, "model = {}", toml_quote(&draft.model));
    let _ = writeln!(out, "api = {}", toml_quote(&draft.api));
    if let Some(url) = &draft.url {
        let _ = writeln!(out, "url = {}", toml_quote(url));
    }
    if let Some(env_name) = &draft.api_key_env {
        let _ = writeln!(out, "api_key_env = {}", toml_quote(env_name));
    } else if let Some(key) = &draft.api_key {
        let _ = writeln!(out, "api_key = {}", toml_quote(key));
    }
    if draft.default {
        out.push_str("default = true\n");
    }
    out
}

enum Chunk {
    Raw(Vec<String>),
    Model {
        name: Option<String>,
        lines: Vec<String>,
    },
}

pub(crate) fn upsert_profile_toml(source: &str, draft: &ProfileDraft) -> Result<String, String> {
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut current: Option<Chunk> = None;
    let mut in_headers = false;

    for (index, raw_line) in source.lines().enumerate() {
        let line_number = index + 1;
        let trimmed = strip_comment(raw_line).trim();
        if let Some(header) = parse_section_header(trimmed) {
            match header {
                SectionHeader::Models => {
                    if let Some(chunk) = current.take() {
                        chunks.push(chunk);
                    }
                    in_headers = false;
                    current = Some(Chunk::Model {
                        name: None,
                        lines: vec![raw_line.to_owned()],
                    });
                    continue;
                }
                SectionHeader::ModelHeaders => {
                    in_headers = true;
                    if let Some(Chunk::Model { lines, .. }) = current.as_mut() {
                        lines.push(raw_line.to_owned());
                    } else {
                        if let Some(chunk) = current.take() {
                            chunks.push(chunk);
                        }
                        current = Some(Chunk::Raw(vec![raw_line.to_owned()]));
                    }
                    continue;
                }
                SectionHeader::Other => {
                    if let Some(chunk) = current.take() {
                        chunks.push(chunk);
                    }
                    in_headers = false;
                    current = Some(Chunk::Raw(vec![raw_line.to_owned()]));
                    continue;
                }
            }
        }

        match current.as_mut() {
            Some(Chunk::Model { name, lines }) => {
                if !in_headers
                    && !trimmed.is_empty()
                    && let Ok((key, raw_value)) = split_key_value(trimmed, line_number)
                    && key == "name"
                    && let Ok(parsed) = parse_value(raw_value)
                {
                    *name = Some(parsed);
                }
                lines.push(raw_line.to_owned());
            }
            Some(Chunk::Raw(lines)) => lines.push(raw_line.to_owned()),
            None => {
                current = Some(Chunk::Raw(vec![raw_line.to_owned()]));
            }
        }
    }
    if let Some(chunk) = current {
        chunks.push(chunk);
    }

    let rendered_new = render_profile_block(draft);
    let new_lines: Vec<String> = rendered_new.lines().map(str::to_owned).collect();
    let mut replaced = false;

    for chunk in &mut chunks {
        if let Chunk::Model { name, lines } = chunk {
            if name.as_deref() == Some(draft.name.as_str()) {
                let trailing_blanks = lines
                    .iter()
                    .rev()
                    .take_while(|line| line.trim().is_empty())
                    .count();
                let mut next = new_lines.clone();
                for _ in 0..trailing_blanks {
                    next.push(String::new());
                }
                *lines = next;
                replaced = true;
            } else if draft.default {
                strip_default_true_line(lines);
            }
        }
    }

    let mut out = String::new();
    for chunk in &chunks {
        let lines = match chunk {
            Chunk::Raw(lines) | Chunk::Model { lines, .. } => lines,
        };
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
    }

    if !replaced {
        if !out.is_empty() && !out.ends_with("\n\n") {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        out.push_str(&rendered_new);
    }

    Ok(out)
}

fn strip_default_true_line(lines: &mut Vec<String>) {
    let mut in_headers = false;
    lines.retain(|line| {
        let trimmed = strip_comment(line).trim();
        if let Some(header) = parse_section_header(trimmed) {
            in_headers = matches!(header, SectionHeader::ModelHeaders);
            return true;
        }
        if in_headers || trimmed.is_empty() {
            return true;
        }
        if let Ok((key, raw_value)) = split_key_value(trimmed, 1)
            && key == "default"
            && parse_value(raw_value).ok().as_deref() == Some("true")
        {
            return false;
        }
        true
    });
}

fn toml_quote(value: &str) -> String {
    serde_json::to_string(value).expect("string JSON serialization cannot fail")
}
