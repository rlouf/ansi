//! Defines model-facing coding profiles independently of provider model names.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::path::Path;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::coding_tools::{FilesystemCodingTools, PI_CODING_TOOL_NAMES};
use crate::model::ModelToolDefinition;

/// Identifies a resolved model-facing profile independently of provider model names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProfileIdentity(String);

impl ProfileIdentity {
    /// Creates an opaque profile identity.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the stable identity used in configuration and diagnostics.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Reports why a user-defined model profile could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelProfileError {
    /// The stable identity was empty or whitespace-only.
    EmptyIdentity,
    /// The profile system prompt was empty or whitespace-only.
    EmptySystemPrompt,
    /// The profile did not select any executable tools.
    EmptyToolSet,
    /// A requested tool has no implementation in this harness.
    UnsupportedTool {
        /// Stores the unrecognized provider-visible name.
        name: String,
    },
    /// A provider-visible tool name appeared more than once.
    DuplicateTool {
        /// Stores the duplicated provider-visible name.
        name: String,
    },
}

impl fmt::Display for ModelProfileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyIdentity => formatter.write_str("profile identity cannot be empty"),
            Self::EmptySystemPrompt => formatter.write_str("profile system prompt cannot be empty"),
            Self::EmptyToolSet => formatter.write_str("profile must expose at least one tool"),
            Self::UnsupportedTool { name } => write!(formatter, "unsupported profile tool {name}"),
            Self::DuplicateTool { name } => write!(formatter, "duplicate profile tool {name}"),
        }
    }
}

impl Error for ModelProfileError {}

/// Selects one packaged model-facing profile from the CLI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum BuiltinModelProfile {
    /// Pi's minimal default surface: read, bash, edit, and write.
    #[default]
    Pi,
    /// The core local Claude Code surface: Read, Write, Edit, Glob, Grep, and Bash.
    ClaudeCode,
}

impl BuiltinModelProfile {
    /// Resolves this packaged selection into a complete profile.
    #[must_use]
    pub fn resolve(self) -> ModelProfile {
        match self {
            Self::Pi => ModelProfile::pi(),
            Self::ClaudeCode => ModelProfile::claude_code(),
        }
    }
}

/// A resolved prompt and executable provider-tool allowlist for one agent session.
///
/// Use [`Self::pi`] or [`Self::claude_code`] for packaged behavior. Embedders can
/// use [`Self::new`] to define their own identity, prompt, and subset or ordering
/// of the tools implemented by this harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelProfile {
    identity: ProfileIdentity,
    tool_definitions: Vec<ModelToolDefinition>,
    system_prompt: String,
}

impl ModelProfile {
    /// Resolves a user-defined profile from supported provider-visible tool names.
    ///
    /// # Errors
    ///
    /// Returns an error for blank identity or prompt values, an empty tool set,
    /// duplicate names, or names not implemented by this harness.
    pub fn new<I, S>(
        identity: ProfileIdentity,
        tool_names: I,
        system_prompt: impl Into<String>,
    ) -> Result<Self, ModelProfileError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        if identity.as_str().trim().is_empty() {
            return Err(ModelProfileError::EmptyIdentity);
        }
        let system_prompt = system_prompt.into();
        if system_prompt.trim().is_empty() {
            return Err(ModelProfileError::EmptySystemPrompt);
        }
        let supported = supported_tool_definitions();
        let mut seen = BTreeSet::new();
        let mut tool_definitions = Vec::new();
        for requested in tool_names {
            let name = requested.as_ref();
            if !seen.insert(name.to_owned()) {
                return Err(ModelProfileError::DuplicateTool {
                    name: name.to_owned(),
                });
            }
            let Some(definition) = supported
                .iter()
                .find(|definition| definition.name() == name)
            else {
                return Err(ModelProfileError::UnsupportedTool {
                    name: name.to_owned(),
                });
            };
            tool_definitions.push(definition.clone());
        }
        if tool_definitions.is_empty() {
            return Err(ModelProfileError::EmptyToolSet);
        }
        Ok(Self {
            identity,
            tool_definitions,
            system_prompt,
        })
    }

    /// Returns the packaged Pi profile used by default.
    #[must_use]
    pub fn pi() -> Self {
        Self::new(
            ProfileIdentity::new("pi"),
            PI_CODING_TOOL_NAMES,
            "You are an expert coding assistant operating inside a Pi-style coding agent harness. Use read to examine files, bash to run commands and search the workspace, edit for precise changes to existing files, and write for new files or complete rewrites. Read an existing file before editing or overwriting it. Keep working until the task is complete, then finish with an ordinary assistant response containing a concise summary and the checks you ran.",
        )
        .expect("the built-in Pi profile must remain valid")
    }

    /// Returns the packaged Claude Code compatibility profile.
    #[must_use]
    pub fn claude_code() -> Self {
        Self::new(
            ProfileIdentity::new("claude-code"),
            ["Read", "Write", "Edit", "Glob", "Grep", "Bash"],
            "You are an expert coding assistant. Help the user by reading files, searching code, running commands, and editing or writing files. Use the available tools when needed. Run tests and other checks through Bash. Keep working until the task is complete, then finish with an ordinary assistant response containing a concise summary and the checks you ran.",
        )
        .expect("the built-in Claude Code profile must remain valid")
    }

    /// Returns this profile's stable identity.
    #[must_use]
    pub const fn identity(&self) -> &ProfileIdentity {
        &self.identity
    }

    /// Returns the ordered names exposed to the model by this profile.
    #[must_use]
    pub fn tool_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.tool_definitions.iter().map(ModelToolDefinition::name)
    }

    /// Returns the provider definitions exposed by this profile.
    #[must_use]
    pub fn tool_definitions(&self) -> &[ModelToolDefinition] {
        &self.tool_definitions
    }

    /// Returns whether this profile authorizes a provider-emitted tool name.
    #[must_use]
    pub fn allows_tool(&self, name: &str) -> bool {
        self.tool_definitions
            .iter()
            .any(|definition| definition.name() == name)
    }

    /// Builds the system prompt for a concrete workspace.
    #[must_use]
    pub fn system_prompt(&self, workspace_root: &Path) -> String {
        format!(
            "{}\n\nCurrent working directory: {}",
            self.system_prompt,
            workspace_root.display()
        )
    }
}

impl Default for ModelProfile {
    fn default() -> Self {
        Self::pi()
    }
}

fn supported_tool_definitions() -> Vec<ModelToolDefinition> {
    let mut definitions = FilesystemCodingTools::pi_definitions();
    definitions.extend(FilesystemCodingTools::definitions());
    definitions
}
