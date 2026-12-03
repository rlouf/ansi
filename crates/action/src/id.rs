//! Stable, transport-independent canonical action identifiers.
//!
//! An [`ActionId`] separates the logical action identity (`gmail.search_threads`)
//! from its filesystem command path (`/tools/gmail/search_threads`) and internal
//! protocol path (`/.actions/gmail/search_threads`).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Why a string is not a valid canonical [`ActionId`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionIdError {
    message: String,
}

impl ActionIdError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ActionIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ActionIdError {}

/// Canonical identifier for a governed action (`<group>.<name>`).
///
/// The group segment uses lowercase ASCII letters, digits, hyphens, and
/// underscores. The action segment accepts ASCII alphanumerics, underscores,
/// hyphens, and dots so third-party MCP tool names remain representable without
/// renaming.
#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct ActionId {
    canonical: String,
    dot: usize,
}

impl ActionId {
    /// Builds a validated canonical identifier from its group and action name.
    ///
    /// # Errors
    ///
    /// Returns [`ActionIdError`] when either segment is empty, exceeds 128
    /// bytes, is `.` or `..`, or contains disallowed characters.
    pub fn new(group: impl Into<String>, name: impl Into<String>) -> Result<Self, ActionIdError> {
        let group = group.into();
        let name = name.into();
        validate_group(&group)?;
        validate_name(&name)?;
        let dot = group.len();
        let canonical = format!("{group}.{name}");
        Ok(Self { canonical, dot })
    }

    /// Returns the namespace/group prefix (for example `"gmail"`).
    #[must_use]
    pub fn group(&self) -> &str {
        &self.canonical[..self.dot]
    }

    /// Returns the action name within its group (for example `"search_threads"`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.canonical[self.dot + 1..]
    }

    /// Returns the canonical `<group>.<name>` string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.canonical
    }

    /// Returns the executable command path (`/tools/<group>/<name>`).
    #[must_use]
    pub fn tool_path(&self) -> String {
        format!("/tools/{}/{}", self.group(), self.name())
    }

    /// Returns the internal 9P action protocol directory (`/.actions/<group>/<name>`).
    #[must_use]
    pub fn protocol_path(&self) -> String {
        format!("/.actions/{}/{}", self.group(), self.name())
    }

    /// Parses an action id from `/tools/<group>/<name>` or
    /// `/.actions/<group>/<name>`.
    ///
    /// # Errors
    ///
    /// Returns [`ActionIdError`] when the path does not match a two-segment
    /// tool or action path.
    pub fn from_path(path: &str) -> Result<Self, ActionIdError> {
        let trimmed = path.trim().trim_end_matches('/');
        let rest = trimmed
            .strip_prefix("/tools/")
            .or_else(|| trimmed.strip_prefix("/.actions/"))
            .or_else(|| trimmed.strip_prefix("/actions/"))
            .or_else(|| trimmed.strip_prefix("tools/"))
            .or_else(|| trimmed.strip_prefix(".actions/"))
            .or_else(|| trimmed.strip_prefix("actions/"))
            .unwrap_or(trimmed);
        let Some((group, name)) = rest.split_once('/') else {
            return Err(ActionIdError::new(format!(
                "action path {path:?} must have the form /tools/<group>/<name>"
            )));
        };
        if name.contains('/') {
            return Err(ActionIdError::new(format!(
                "action path {path:?} has unexpected nested segments"
            )));
        }
        Self::new(group, name)
    }
}

impl FromStr for ActionId {
    type Err = ActionIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let Some((group, name)) = value.split_once('.') else {
            return Err(ActionIdError::new(format!(
                "action id {value:?} must use <group>.<name> form"
            )));
        };
        Self::new(group, name)
    }
}

impl fmt::Display for ActionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.canonical)
    }
}

impl Serialize for ActionId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.canonical)
    }
}

impl<'de> Deserialize<'de> for ActionId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

fn validate_group(group: &str) -> Result<(), ActionIdError> {
    if group.is_empty() || group.len() > 128 || group == "." || group == ".." {
        return Err(ActionIdError::new(format!(
            "invalid action group {group:?}"
        )));
    }
    let mut bytes = group.bytes();
    let Some(first) = bytes.next() else {
        return Err(ActionIdError::new("action group must not be empty"));
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(ActionIdError::new(format!(
            "action group {group:?} must start with a lowercase letter or digit"
        )));
    }
    if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') {
        return Err(ActionIdError::new(format!(
            "action group {group:?} must contain only lowercase letters, digits, '-' or '_'"
        )));
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), ActionIdError> {
    if name.is_empty() || name.len() > 128 || name == "." || name == ".." {
        return Err(ActionIdError::new(format!("invalid action name {name:?}")));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(ActionIdError::new(format!(
            "action name {name:?} must contain only ASCII alphanumerics, '-', '_', or '.'"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ActionId;

    #[test]
    fn parses_canonical_ids_and_paths() {
        let id: ActionId = "gmail.search_threads".parse().unwrap();
        assert_eq!(id.group(), "gmail");
        assert_eq!(id.name(), "search_threads");
        assert_eq!(id.tool_path(), "/tools/gmail/search_threads");
        assert_eq!(id.protocol_path(), "/.actions/gmail/search_threads");
        assert_eq!(
            ActionId::from_path("/tools/gmail/search_threads").unwrap(),
            id
        );
        assert_eq!(
            ActionId::from_path("/.actions/gmail/search_threads/").unwrap(),
            id
        );
    }

    #[test]
    fn supports_dotted_third_party_mcp_names() {
        let id = ActionId::new("example", "tools.search").unwrap();
        assert_eq!(id.as_str(), "example.tools.search");
        let parsed: ActionId = id.as_str().parse().unwrap();
        assert_eq!(parsed, id);
    }
}
