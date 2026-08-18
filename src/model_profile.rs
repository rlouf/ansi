//! Defines model-facing coding profiles independently of provider model names.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::path::Path;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::coding_tools::{FilesystemCodingTools, PI_CODING_TOOL_NAMES};
use crate::conversation::ToolCall;
use crate::model::ModelToolDefinition;
use crate::shell_command::{ShellCommandAction, ShellCommandCodec, ShellCommandError};

/// The internal correlation name used for assistant-authored shell-command text.
pub(crate) const SHELL_COMMAND_CALL_NAME: &str = "shell_command";

/// Identifies one current coding action independently of its presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Reads one file.
    Read,
    /// Searches workspace paths or contents.
    Search,
    /// Performs exact file mutation.
    Edit,
    /// Creates or completely rewrites a file.
    Write,
    /// Runs a general shell command.
    Bash,
}

/// Identifies one model-facing representation of a current coding action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPresentation {
    /// Uses a provider-native function call with JSON Schema arguments.
    StructuredCall,
    /// Uses one familiar command from a constrained shell-like language.
    ShellCommand,
}

/// Reports an action/presentation pairing without an implemented codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionSurfaceError {
    kind: ActionKind,
    presentation: ToolPresentation,
}

impl fmt::Display for ActionSurfaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{:?} cannot use {:?}: no codec is implemented",
            self.kind, self.presentation
        )
    }
}

impl Error for ActionSurfaceError {}

impl ActionSurfaceError {
    /// Returns the action whose requested presentation is unsupported.
    #[must_use]
    pub const fn kind(&self) -> ActionKind {
        self.kind
    }

    /// Returns the unsupported presentation requested for the action.
    #[must_use]
    pub const fn presentation(&self) -> ToolPresentation {
        self.presentation
    }
}

/// Stores the resolved presentation of every current coding action.
///
/// Explicit fields preserve exhaustive compiler pressure when a new action is
/// added. Construction rejects presentation choices without an implemented
/// codec rather than silently falling back to structured calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ActionSurface {
    read: ToolPresentation,
    search: ToolPresentation,
    edit: ToolPresentation,
    write: ToolPresentation,
    bash: ToolPresentation,
}

impl ActionSurface {
    /// Returns a surface using provider-native structured calls for every action.
    #[must_use]
    pub const fn structured_calls() -> Self {
        Self {
            read: ToolPresentation::StructuredCall,
            search: ToolPresentation::StructuredCall,
            edit: ToolPresentation::StructuredCall,
            write: ToolPresentation::StructuredCall,
            bash: ToolPresentation::StructuredCall,
        }
    }

    /// Returns the familiar-command preset for reads and searches.
    #[must_use]
    pub const fn familiar_shell_commands() -> Self {
        Self {
            read: ToolPresentation::ShellCommand,
            search: ToolPresentation::ShellCommand,
            edit: ToolPresentation::StructuredCall,
            write: ToolPresentation::StructuredCall,
            bash: ToolPresentation::StructuredCall,
        }
    }

    /// Replaces one action's presentation after verifying codec support.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested action/presentation pairing has no
    /// implementation. Currently only reads and searches support shell commands.
    pub fn with_presentation(
        mut self,
        kind: ActionKind,
        presentation: ToolPresentation,
    ) -> Result<Self, ActionSurfaceError> {
        if presentation == ToolPresentation::ShellCommand
            && !matches!(kind, ActionKind::Read | ActionKind::Search)
        {
            return Err(ActionSurfaceError { kind, presentation });
        }
        match kind {
            ActionKind::Read => self.read = presentation,
            ActionKind::Search => self.search = presentation,
            ActionKind::Edit => self.edit = presentation,
            ActionKind::Write => self.write = presentation,
            ActionKind::Bash => self.bash = presentation,
        }
        Ok(self)
    }

    /// Returns the resolved presentation for one current action kind.
    #[must_use]
    pub const fn presentation_for(self, kind: ActionKind) -> ToolPresentation {
        match kind {
            ActionKind::Read => self.read,
            ActionKind::Search => self.search,
            ActionKind::Edit => self.edit,
            ActionKind::Write => self.write,
            ActionKind::Bash => self.bash,
        }
    }
}

impl Default for ActionSurface {
    fn default() -> Self {
        Self::structured_calls()
    }
}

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

/// Defines a profile before its tool names are resolved against a harness.
///
/// This is the form user packages compile into a [`crate::Harness`]. Resolution
/// verifies that every selected name has a registered implementation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelProfileConfig {
    identity: ProfileIdentity,
    tool_names: Vec<String>,
    system_prompt: String,
    action_surface: ActionSurface,
}

impl ModelProfileConfig {
    /// Defines a profile using ordered provider-visible tool names.
    ///
    /// # Errors
    ///
    /// Returns an error for a blank identity or prompt, an empty tool set, or
    /// duplicate tool names. Tool availability is checked when resolved.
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
        let mut seen = BTreeSet::new();
        let mut resolved_names = Vec::new();
        for requested in tool_names {
            let name = requested.as_ref();
            if !seen.insert(name.to_owned()) {
                return Err(ModelProfileError::DuplicateTool {
                    name: name.to_owned(),
                });
            }
            resolved_names.push(name.to_owned());
        }
        if resolved_names.is_empty() {
            return Err(ModelProfileError::EmptyToolSet);
        }
        Ok(Self {
            identity,
            tool_names: resolved_names,
            system_prompt,
            action_surface: ActionSurface::structured_calls(),
        })
    }

    /// Replaces the action presentation selected by this profile definition.
    #[must_use]
    pub const fn with_action_surface(mut self, action_surface: ActionSurface) -> Self {
        self.action_surface = action_surface;
        self
    }

    /// Returns this definition's stable identity.
    #[must_use]
    pub const fn identity(&self) -> &ProfileIdentity {
        &self.identity
    }

    /// Resolves this definition against compiled provider tool definitions.
    ///
    /// # Errors
    ///
    /// Returns an error when any selected name lacks an implementation.
    pub fn resolve(
        self,
        supported: &[ModelToolDefinition],
    ) -> Result<ModelProfile, ModelProfileError> {
        let mut tool_definitions = Vec::with_capacity(self.tool_names.len());
        for name in self.tool_names {
            let Some(definition) = supported
                .iter()
                .find(|definition| definition.name() == name)
            else {
                return Err(ModelProfileError::UnsupportedTool { name });
            };
            tool_definitions.push(definition.clone());
        }
        Ok(ModelProfile {
            identity: self.identity,
            tool_definitions,
            system_prompt: self.system_prompt,
            action_surface: self.action_surface,
        })
    }
}

/// Identifies one built-in model-facing profile for programmatic resolution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum BuiltinModelProfile {
    /// Pi's minimal default surface: read, bash, edit, and write.
    #[default]
    Pi,
    /// The core local Claude Code surface: Read, Write, Edit, Glob, Grep, and Bash.
    ClaudeCode,
    /// Constrained `cat`/`rg` commands with structured mutation and Bash calls.
    #[value(alias = "hybrid-typed-shell")]
    ShellCommand,
}

impl BuiltinModelProfile {
    /// Resolves this packaged selection into a complete profile.
    #[must_use]
    pub fn resolve(self) -> ModelProfile {
        match self {
            Self::Pi => ModelProfile::pi(),
            Self::ClaudeCode => ModelProfile::claude_code(),
            Self::ShellCommand => ModelProfile::shell_command(),
        }
    }
}

/// A resolved prompt and executable provider-tool allowlist for one agent session.
///
/// Use [`Self::pi`], [`Self::claude_code`], or [`Self::shell_command`] for
/// packaged behavior. Embedders can use [`Self::new`] to define their own
/// identity, prompt, tool ordering, and [`ActionSurface`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelProfile {
    identity: ProfileIdentity,
    tool_definitions: Vec<ModelToolDefinition>,
    system_prompt: String,
    action_surface: ActionSurface,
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
        let supported = supported_tool_definitions();
        ModelProfileConfig::new(identity, tool_names, system_prompt)?.resolve(&supported)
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

    /// Returns the profile that presents reads and searches as familiar commands.
    #[must_use]
    pub fn shell_command() -> Self {
        Self::new(
            ProfileIdentity::new("shell-command"),
            ["Read", "Grep", "Edit", "Write", "Bash"],
            "You are an expert coding assistant using a constrained shell-command interface for familiar operations. To read a file, respond with exactly one canonical `cat PATH` command and no other text. To search file contents, respond with exactly one canonical `rg QUERY` command and no other text. Use the structured Edit and Write tools for mutations and Bash for general commands, including tests. Do not wrap shell commands in Markdown fences. Any ordinary assistant response without a command or tool call completes the task.",
        )
        .expect("the built-in shell-command profile must remain valid")
        .with_action_surface(ActionSurface::familiar_shell_commands())
    }

    /// Replaces the action presentation while preserving identity, prompt, and tools.
    #[must_use]
    pub const fn with_action_surface(mut self, action_surface: ActionSurface) -> Self {
        self.action_surface = action_surface;
        self
    }

    /// Returns this profile's stable identity.
    #[must_use]
    pub const fn identity(&self) -> &ProfileIdentity {
        &self.identity
    }

    /// Returns how this profile presents current coding actions to the model.
    #[must_use]
    pub const fn action_surface(&self) -> ActionSurface {
        self.action_surface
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

    /// Returns only the structured definitions visible in provider requests.
    #[must_use]
    pub fn model_tool_definitions(&self) -> Vec<ModelToolDefinition> {
        self.tool_definitions
            .iter()
            .filter(|definition| {
                tool_action_kind(definition.name()).is_none_or(|kind| {
                    self.action_surface.presentation_for(kind) == ToolPresentation::StructuredCall
                })
            })
            .cloned()
            .collect()
    }

    /// Returns whether this profile authorizes a provider-emitted tool name.
    #[must_use]
    pub fn allows_tool(&self, name: &str) -> bool {
        self.tool_definitions
            .iter()
            .any(|definition| definition.name() == name)
    }

    /// Returns whether a provider-native structured call uses the selected presentation.
    #[must_use]
    pub fn allows_structured_tool(&self, name: &str) -> bool {
        self.allows_tool(name)
            && tool_action_kind(name).is_none_or(|kind| {
                self.action_surface.presentation_for(kind) == ToolPresentation::StructuredCall
            })
    }

    /// Returns whether assistant text should be interpreted as a shell command.
    #[must_use]
    pub fn recognizes_shell_command(&self, text: &str) -> bool {
        let kind = if starts_with_command(text, "cat") {
            Some(ActionKind::Read)
        } else if starts_with_command(text, "rg") {
            Some(ActionKind::Search)
        } else {
            None
        };
        kind.is_some_and(|kind| {
            self.action_surface.presentation_for(kind) == ToolPresentation::ShellCommand
                && ShellCommandCodec::recognizes(text)
        })
    }

    /// Lowers canonical shell-command text into one executable internal tool call.
    ///
    /// # Errors
    ///
    /// Returns a typed syntax error or an unavailable-action error when this
    /// profile does not include the decoded implementation.
    pub fn lower_shell_command(
        &self,
        call_id: impl Into<String>,
        command: &str,
    ) -> Result<ToolCall, ShellCommandError> {
        let call_id = call_id.into();
        match ShellCommandCodec::decode(command)? {
            ShellCommandAction::Read { .. }
                if self.action_surface.presentation_for(ActionKind::Read)
                    != ToolPresentation::ShellCommand =>
            {
                Err(ShellCommandError::UnavailableAction { action: "read" })
            }
            ShellCommandAction::Read { path } if self.allows_tool("Read") => Ok(ToolCall::new(
                call_id,
                "Read",
                serde_json::json!({"file_path": path}).to_string(),
            )),
            ShellCommandAction::Read { path } if self.allows_tool("read") => Ok(ToolCall::new(
                call_id,
                "read",
                serde_json::json!({"path": path}).to_string(),
            )),
            ShellCommandAction::Read { .. } => {
                Err(ShellCommandError::UnavailableAction { action: "read" })
            }
            ShellCommandAction::Search { .. }
                if self.action_surface.presentation_for(ActionKind::Search)
                    != ToolPresentation::ShellCommand =>
            {
                Err(ShellCommandError::UnavailableAction { action: "search" })
            }
            ShellCommandAction::Search { query } if self.allows_tool("Grep") => Ok(ToolCall::new(
                call_id,
                "Grep",
                serde_json::json!({"pattern": query, "output_mode": "content"}).to_string(),
            )),
            ShellCommandAction::Search { .. } => {
                Err(ShellCommandError::UnavailableAction { action: "search" })
            }
        }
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

fn tool_action_kind(name: &str) -> Option<ActionKind> {
    match name {
        "Read" | "read" => Some(ActionKind::Read),
        "Glob" | "Grep" => Some(ActionKind::Search),
        "Edit" | "edit" => Some(ActionKind::Edit),
        "Write" | "write" => Some(ActionKind::Write),
        "Bash" | "bash" => Some(ActionKind::Bash),
        _ => None,
    }
}

fn starts_with_command(text: &str, command: &str) -> bool {
    text == command
        || text
            .strip_prefix(command)
            .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
}
