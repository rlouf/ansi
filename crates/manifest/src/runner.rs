//! Selects which execution harness drives turns for an authored agent.
//!
//! Keeping runner selection explicit in the manifest lets the runtime dispatch
//! between the built-in `ansi-agent` harness and external harnesses (Claude
//! Code, Codex, ACP) while rejecting native-only prompt settings at parse time.

use std::fmt;

use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Identifies which execution harness drives turns for an authored agent.
///
/// # Examples
///
/// ```
/// assert_eq!(ansi_manifest::RunnerKind::Native.as_str(), "native");
/// assert_eq!(ansi_manifest::RunnerKind::Claude.as_str(), "claude");
/// ```
#[derive(
    Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RunnerKind {
    /// Built-in `ansi-agent` loop with `/context/` virtual memory and hooks.
    #[default]
    Native,
    /// External Claude Code CLI harness.
    Claude,
    /// External Codex CLI harness.
    Codex,
    /// External Agent Client Protocol (ACP) harness.
    Acp,
}

impl RunnerKind {
    /// Returns the canonical lowercase runner name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Acp => "acp",
        }
    }

    /// Returns whether this runner is the built-in `ansi-agent` harness.
    pub fn is_native(self) -> bool {
        matches!(self, Self::Native)
    }

    /// Parses a canonical runner name.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "native" => Some(Self::Native),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "acp" => Some(Self::Acp),
            _ => None,
        }
    }
}

impl fmt::Display for RunnerKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Declares the execution harness and optional adapter command for an agent.
///
/// Serializes as a plain runner string (e.g. `"claude"`) when `command` is
/// empty, and as an object `{"kind": ..., "command": [...]}` otherwise.
///
/// # Examples
///
/// ```
/// let runner = ansi_manifest::RunnerSpec::new(ansi_manifest::RunnerKind::Codex);
/// assert_eq!(serde_json::to_value(&runner).unwrap(), serde_json::json!("codex"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerSpec {
    /// Built-in or external harness kind.
    pub kind: RunnerKind,
    /// Optional executable and arguments (required for `acp`, forbidden for `native`).
    pub command: Vec<String>,
}

impl RunnerSpec {
    /// Creates a runner declaration with no custom command override.
    pub fn new(kind: RunnerKind) -> Self {
        Self {
            kind,
            command: Vec::new(),
        }
    }

    /// Creates a native runner declaration.
    pub fn native() -> Self {
        Self::new(RunnerKind::Native)
    }

    /// Returns whether this declaration selects the built-in native runner.
    pub fn is_native(&self) -> bool {
        self.kind.is_native()
    }
}

impl Default for RunnerSpec {
    fn default() -> Self {
        Self::native()
    }
}

impl Serialize for RunnerSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.command.is_empty() {
            return serializer.serialize_str(self.kind.as_str());
        }
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("kind", &self.kind)?;
        map.serialize_entry("command", &self.command)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for RunnerSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RunnerSpecVisitor;

        impl<'de> Visitor<'de> for RunnerSpecVisitor {
            type Value = RunnerSpec;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a runner name string or runner configuration object")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                let kind = RunnerKind::parse(value).ok_or_else(|| {
                    E::custom(format!(
                        "unknown runner {value:?}; expected native, claude, codex, or acp"
                    ))
                })?;
                Ok(RunnerSpec::new(kind))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut kind = None;
                let mut command = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value::<RunnerKind>()?);
                        }
                        "command" => {
                            if !command.is_empty() {
                                return Err(de::Error::duplicate_field("command"));
                            }
                            command = map.next_value::<Vec<String>>()?;
                        }
                        other => {
                            return Err(de::Error::unknown_field(other, &["kind", "command"]));
                        }
                    }
                }
                let kind = kind.ok_or_else(|| de::Error::missing_field("kind"))?;
                Ok(RunnerSpec { kind, command })
            }
        }

        deserializer.deserialize_any(RunnerSpecVisitor)
    }
}
