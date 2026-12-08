//! Parsing and validation of what a request names: session, actor and
//! workspace identifiers and timeouts are checked here, before any path is
//! joined or any shell is started, so a hostile name never reaches the filesystem.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use super::wire::{CommandRequest, DEFAULT_TIMEOUT_MS, IDENTIFIER_MAX_BYTES, MAX_TIMEOUT_MS};

const MAX_LAUNCH_ARGS: usize = 256;
const MAX_LAUNCH_ENV_VARS: usize = 64;
const MAX_ENV_KEY_BYTES: usize = 128;
const MAX_ENV_VALUE_BYTES: usize = 16 * 1024;
const MAX_READ_ONLY_PATHS: usize = 64;
const MAX_READ_ONLY_PATH_BYTES: usize = 1024;

pub(super) fn parse_request(line: &str) -> Result<CommandRequest, String> {
    serde_json::from_str(line).map_err(|error| format!("invalid request: {error}"))
}

fn validate_identifier(value: &str, description: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{description} cannot be empty"));
    }
    if value.len() > IDENTIFIER_MAX_BYTES {
        return Err(format!(
            "{description} cannot exceed {IDENTIFIER_MAX_BYTES} bytes"
        ));
    }
    for byte in value.bytes() {
        let valid = byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_';
        if !valid {
            return Err(format!(
                "{description} can contain only ASCII letters, digits, '-' and '_'"
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct SessionId(pub(super) String);

impl SessionId {
    pub(super) fn parse(value: &str) -> Result<Self, String> {
        validate_identifier(value, "session")?;
        Ok(Self(value.to_string()))
    }
}

#[derive(Debug)]
pub(super) struct ActorId(String);

impl ActorId {
    pub(super) fn parse(value: &str) -> Result<Self, String> {
        validate_identifier(value, "actor")?;
        Ok(Self(value.to_string()))
    }
}

#[derive(Debug)]
pub(super) struct WorkspaceName(String);

impl WorkspaceName {
    pub(super) fn parse(value: &str) -> Result<Self, String> {
        if value.is_empty() || value.len() > 4096 {
            return Err("workspace must contain 1–4096 bytes".into());
        }
        for component in value.split('/') {
            if component.is_empty()
                || component == "."
                || component == ".."
                || component.contains('\0')
            {
                return Err(
                    "workspace must be a relative path without empty, dot or parent components"
                        .into(),
                );
            }
        }
        Ok(Self(value.to_string()))
    }
}

pub(super) fn select_workspace(root: &Path, workspace: &WorkspaceName) -> Result<PathBuf, String> {
    let WorkspaceName(workspace) = workspace;
    let workspace = root.join(workspace);
    let metadata = std::fs::symlink_metadata(&workspace)
        .map_err(|error| format!("workspace {} is unavailable: {error}", workspace.display()))?;
    if metadata.file_type().is_symlink() {
        return Err("workspace must not be a symbolic link".to_string());
    }
    if !metadata.is_dir() {
        return Err("workspace must be a directory".to_string());
    }
    let workspace = workspace
        .canonicalize()
        .map_err(|error| format!("workspace could not be resolved: {error}"))?;
    if workspace == root || !workspace.starts_with(root) {
        return Err("workspace must remain beneath the workspace root".to_string());
    }
    Ok(workspace)
}

pub(super) fn select_actor(root: &Path, actor: &ActorId) -> Result<PathBuf, String> {
    let ActorId(actor) = actor;
    let actor = root.join(actor);
    let metadata = std::fs::symlink_metadata(&actor)
        .map_err(|error| format!("actor {} is unavailable: {error}", actor.display()))?;
    if metadata.file_type().is_symlink() {
        return Err("actor must not be a symbolic link".to_string());
    }
    if !metadata.is_dir() {
        return Err("actor must be a directory".to_string());
    }
    let actor = actor
        .canonicalize()
        .map_err(|error| format!("actor could not be resolved: {error}"))?;
    if actor.parent() != Some(root) {
        return Err("actor must be a direct child of the actor root".to_string());
    }
    for required in ["help", "self"] {
        let path = actor.join(required);
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            format!(
                "actor {} has no regular {required} file: {error}",
                actor.display()
            )
        })?;
        if !metadata.is_file() {
            return Err(format!(
                "actor {} has no regular {required} file",
                actor.display()
            ));
        }
    }
    let skills = actor.join("skills");
    let metadata = std::fs::symlink_metadata(&skills)
        .map_err(|error| format!("actor {} has no skills directory: {error}", actor.display()))?;
    if metadata.file_type().is_symlink() {
        return Err("actor skills must not be a symbolic link".to_string());
    }
    if !metadata.is_dir() {
        return Err("actor skills must be a directory".to_string());
    }
    let help = skills.join("help");
    let metadata = std::fs::symlink_metadata(&help).map_err(|error| {
        format!(
            "actor {} has no regular skills/help file: {error}",
            actor.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "actor {} has no regular skills/help file",
            actor.display()
        ));
    }
    Ok(actor)
}

pub(super) fn validate_launch_options(
    command: &[String],
    env: &BTreeMap<String, String>,
    read_only: &[String],
) -> Result<(), String> {
    validate_read_only(read_only)?;
    if command.len() > MAX_LAUNCH_ARGS {
        return Err(format!("command cannot exceed {MAX_LAUNCH_ARGS} arguments"));
    }
    if let Some(program) = command.first()
        && program.trim().is_empty()
    {
        return Err("command executable cannot be empty".to_string());
    }
    for arg in command {
        if arg.as_bytes().contains(&0) {
            return Err("command arguments cannot contain NUL bytes".to_string());
        }
    }
    if env.len() > MAX_LAUNCH_ENV_VARS {
        return Err(format!("env cannot exceed {MAX_LAUNCH_ENV_VARS} variables"));
    }
    for (key, value) in env {
        if key.is_empty() || key.len() > MAX_ENV_KEY_BYTES {
            return Err(format!(
                "env variable name must contain 1–{MAX_ENV_KEY_BYTES} bytes"
            ));
        }
        let mut bytes = key.bytes();
        let valid_first = matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_');
        let valid_rest = bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid_first || !valid_rest {
            return Err(format!("invalid env variable name {key:?}"));
        }
        if value.len() > MAX_ENV_VALUE_BYTES || value.as_bytes().contains(&0) {
            return Err(format!("invalid env value for {key:?}"));
        }
    }
    Ok(())
}

/// Checks that every read-only path names something inside the workspace:
/// relative, with no empty, dot or parent components.
fn validate_read_only(paths: &[String]) -> Result<(), String> {
    if paths.len() > MAX_READ_ONLY_PATHS {
        return Err(format!(
            "read_only cannot exceed {MAX_READ_ONLY_PATHS} paths"
        ));
    }
    for path in paths {
        if path.is_empty() || path.len() > MAX_READ_ONLY_PATH_BYTES {
            return Err(format!(
                "read_only path must contain 1–{MAX_READ_ONLY_PATH_BYTES} bytes"
            ));
        }
        let relative = path.strip_suffix('/').unwrap_or(path);
        let valid = relative.split('/').all(|component| {
            !component.is_empty()
                && component != "."
                && component != ".."
                && !component.contains('\0')
        });
        if !valid {
            return Err(format!(
                "read_only path {path:?} must be relative, without empty, dot or parent components (one trailing / marks a directory)"
            ));
        }
    }
    Ok(())
}

pub(super) fn request_timeout(timeout_ms: Option<u64>) -> Result<Duration, String> {
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms == 0 {
        return Err("timeout_ms must be greater than zero".to_string());
    }
    if timeout_ms > MAX_TIMEOUT_MS {
        return Err(format!("timeout_ms cannot exceed {MAX_TIMEOUT_MS}"));
    }
    Ok(Duration::from_millis(timeout_ms))
}

#[cfg(test)]
mod tests;
