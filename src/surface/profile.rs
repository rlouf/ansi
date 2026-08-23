//! Defines authored model profiles and their presentation bindings.

use std::path::Path;

use clap::ValueEnum;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::capability::CapabilityId;
use crate::capability::builtin::{FS_EDIT, FS_GLOB, FS_READ, FS_SEARCH, FS_WRITE, PROCESS_BASH};
use crate::capability::parallel::{WEB_FETCH, WEB_SEARCH, fetch_contract, search_contract};
use crate::provider::model::ModelToolDefinition;
use crate::surface::builtin::{claude_definitions, pi_definitions};
use crate::surface::presentation::{
    CommandCodec, CommandTool, CommandTrigger, PresentationError, StructuredTool, ToolBinding,
    ToolPresentation,
};
use crate::surface::shell::{ShellCommandAction, ShellCommandCodec};

/// Identifies a model-facing profile independently of provider model names.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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

impl From<&str> for ProfileIdentity {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for ProfileIdentity {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// An authored prompt and ordered set of model-to-capability bindings.
#[derive(Debug, Clone)]
pub struct ModelProfile {
    identity: ProfileIdentity,
    system_prompt: String,
    bindings: Vec<ToolBinding>,
}

impl ModelProfile {
    /// Creates an authored profile. The runtime validates it during `build()`.
    #[must_use]
    pub fn new(identity: impl Into<ProfileIdentity>, system_prompt: impl Into<String>) -> Self {
        Self {
            identity: identity.into(),
            system_prompt: system_prompt.into(),
            bindings: Vec::new(),
        }
    }

    /// Adds one model presentation of an internal capability.
    #[must_use]
    pub fn bind(mut self, presentation: impl ToolPresentation + 'static) -> Self {
        self.bindings.push(ToolBinding::new(presentation));
        self
    }

    /// Adds an already type-erased presentation binding.
    #[must_use]
    pub fn bind_binding(mut self, binding: ToolBinding) -> Self {
        self.bindings.push(binding);
        self
    }

    /// Returns this profile's stable identity.
    #[must_use]
    pub const fn identity(&self) -> &ProfileIdentity {
        &self.identity
    }

    /// Returns the authored system prompt without workspace context.
    #[must_use]
    pub fn base_system_prompt(&self) -> &str {
        &self.system_prompt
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

    pub(crate) fn bindings(&self) -> &[ToolBinding] {
        &self.bindings
    }

    /// Returns the packaged Pi profile used by default.
    #[must_use]
    pub fn pi() -> Self {
        Self::new(
            "pi",
            "You are an expert coding assistant operating inside ansi with a Pi-style tool profile. Use read to examine files, bash to run commands and search the workspace, edit for precise changes to existing files, and write for new files or complete rewrites. Read an existing file before editing or overwriting it. Keep working until the task is complete, then finish with an ordinary assistant response containing a concise summary and the checks you ran.",
        )
        .bind(pi::read())
        .bind(pi::bash())
        .bind(pi::edit())
        .bind(pi::write())
    }

    /// Returns the packaged Claude Code compatibility profile.
    #[must_use]
    pub fn claude_code() -> Self {
        Self::new(
            "claude-code",
            "You are an expert coding assistant. Help the user by reading files, searching code, running commands, and editing or writing files. Use the available tools when needed. Run tests and other checks through Bash. Keep working until the task is complete, then finish with an ordinary assistant response containing a concise summary and the checks you ran.",
        )
        .bind(claude::read())
        .bind(claude::write())
        .bind(claude::edit())
        .bind(claude::glob())
        .bind(claude::grep())
        .bind(claude::bash())
    }

    /// Returns the profile that presents reads and searches as constrained commands.
    #[must_use]
    pub fn shell_command() -> Self {
        Self::new(
            "shell-command",
            "You are an expert coding assistant using a constrained shell-command interface for familiar operations. To read a file, respond with exactly one canonical `cat PATH` command and no other text. To search file contents, respond with exactly one canonical `rg QUERY` command and no other text. Use the structured Edit and Write tools for mutations and Bash for general commands, including tests. Do not wrap shell commands in Markdown fences. Any ordinary assistant response without a command or tool call completes the task.",
        )
        .bind(shell::cat_read())
        .bind(shell::rg_search())
        .bind(claude::edit())
        .bind(claude::write())
        .bind(claude::bash())
    }
}

impl Default for ModelProfile {
    fn default() -> Self {
        Self::pi()
    }
}

/// Identifies one packaged model-facing profile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum BuiltinModelProfile {
    /// Pi's minimal default surface.
    #[default]
    Pi,
    /// The core local Claude Code surface.
    ClaudeCode,
    /// Constrained `cat`/`rg` commands with structured mutations and Bash.
    ShellCommand,
}

impl BuiltinModelProfile {
    /// Resolves this packaged selection into a complete authored profile.
    #[must_use]
    pub fn resolve(self) -> ModelProfile {
        match self {
            Self::Pi => ModelProfile::pi(),
            Self::ClaudeCode => ModelProfile::claude_code(),
            Self::ShellCommand => ModelProfile::shell_command(),
        }
    }
}

/// Packaged Pi-compatible presentation bindings.
pub mod pi {
    use super::*;

    /// Presents canonical file reads as Pi's lowercase `read` function.
    pub fn read() -> StructuredTool {
        let definitions = pi_definitions();
        identity(FS_READ, definition(&definitions, "read"))
    }

    /// Presents canonical process execution as Pi's lowercase `bash` function.
    pub fn bash() -> StructuredTool {
        let definitions = pi_definitions();
        mapped(PROCESS_BASH, &definitions, "bash", pi_bash)
    }

    /// Presents canonical exact edits as Pi's batched lowercase `edit` function.
    pub fn edit() -> StructuredTool {
        let definitions = pi_definitions();
        mapped(FS_EDIT, &definitions, "edit", pi_edit)
    }

    /// Presents canonical file writes as Pi's lowercase `write` function.
    pub fn write() -> StructuredTool {
        let definitions = pi_definitions();
        identity(FS_WRITE, definition(&definitions, "write"))
    }
}

/// Packaged Claude Code-compatible presentation bindings.
pub mod claude {
    use super::*;

    /// Presents canonical reads as `Read`.
    pub fn read() -> StructuredTool {
        let definitions = claude_definitions();
        mapped(FS_READ, &definitions, "Read", claude_read)
    }

    /// Presents canonical writes as `Write`.
    pub fn write() -> StructuredTool {
        let definitions = claude_definitions();
        mapped(FS_WRITE, &definitions, "Write", claude_write)
    }

    /// Presents canonical exact edits as `Edit`.
    pub fn edit() -> StructuredTool {
        let definitions = claude_definitions();
        mapped(FS_EDIT, &definitions, "Edit", claude_edit)
    }

    /// Presents canonical globbing as `Glob`.
    pub fn glob() -> StructuredTool {
        let definitions = claude_definitions();
        identity(FS_GLOB, definition(&definitions, "Glob"))
    }

    /// Presents canonical content search as `Grep`.
    pub fn grep() -> StructuredTool {
        let definitions = claude_definitions();
        mapped(FS_SEARCH, &definitions, "Grep", claude_grep)
    }

    /// Presents canonical process execution as `Bash`.
    pub fn bash() -> StructuredTool {
        let definitions = claude_definitions();
        mapped(PROCESS_BASH, &definitions, "Bash", claude_bash)
    }
}

/// Packaged constrained-command presentation bindings.
pub mod shell {
    use super::*;

    /// Presents canonical reads as strict `cat PATH` assistant text.
    pub fn cat_read() -> impl ToolPresentation {
        CommandTool::new(
            CapabilityId::new(FS_READ),
            CommandTrigger::new("cat"),
            "shell_command",
            CatCodec,
        )
    }

    /// Presents canonical searches as strict `rg QUERY` assistant text.
    pub fn rg_search() -> impl ToolPresentation {
        CommandTool::new(
            CapabilityId::new(FS_SEARCH),
            CommandTrigger::new("rg"),
            "shell_command",
            RgCodec,
        )
    }
}

/// Packaged web-tool presentation bindings.
pub mod web {
    use super::*;

    /// Presents canonical web search as `search_web`.
    pub fn search() -> StructuredTool {
        StructuredTool::new(
            CapabilityId::new(WEB_SEARCH),
            ModelToolDefinition::new(
                "search_web",
                "Search the web for current or factual information. Provide one to five concise keyword queries and a self-contained objective when context would improve relevance.",
                search_contract().canonical_parameters().clone(),
            ),
        )
    }

    /// Presents canonical URL extraction as `fetch_url`.
    pub fn fetch() -> StructuredTool {
        StructuredTool::new(
            CapabilityId::new(WEB_FETCH),
            ModelToolDefinition::new(
                "fetch_url",
                "Fetch relevant content from up to twenty public URLs. Use an objective for focused excerpts and request full_content only when the complete page is needed.",
                fetch_contract().canonical_parameters().clone(),
            ),
        )
    }
}

fn definition(definitions: &[ModelToolDefinition], name: &str) -> ModelToolDefinition {
    definitions
        .iter()
        .find(|definition| definition.name() == name)
        .cloned()
        .unwrap_or_else(|| panic!("missing packaged definition {name}"))
}

fn identity(target: &str, definition: ModelToolDefinition) -> StructuredTool {
    StructuredTool::new(CapabilityId::new(target), definition)
}

fn mapped(
    target: &str,
    definitions: &[ModelToolDefinition],
    name: &str,
    decoder: fn(serde_json::Value) -> Result<serde_json::Value, PresentationError>,
) -> StructuredTool {
    StructuredTool::new(CapabilityId::new(target), definition(definitions, name))
        .decode_with(decoder)
}

fn decode<T: DeserializeOwned>(
    value: serde_json::Value,
    name: &str,
) -> Result<T, PresentationError> {
    serde_json::from_value(value)
        .map_err(|error| PresentationError::new(format!("{name} arguments are invalid: {error}")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PiBash {
    command: String,
    timeout: Option<f64>,
}

fn pi_bash(value: serde_json::Value) -> Result<serde_json::Value, PresentationError> {
    let arguments: PiBash = decode(value, "bash")?;
    let timeout_millis = arguments
        .timeout
        .map(|seconds| {
            if !seconds.is_finite() || seconds <= 0.0 || seconds * 1_000.0 > u64::MAX as f64 {
                Err(PresentationError::new(
                    "bash timeout must be a positive finite number",
                ))
            } else {
                Ok((seconds * 1_000.0).round() as u64)
            }
        })
        .transpose()?;
    Ok(serde_json::json!({"command": arguments.command, "timeout_millis": timeout_millis}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct PiEditOperation {
    old_text: String,
    new_text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PiEdit {
    path: String,
    edits: Vec<PiEditOperation>,
}

fn pi_edit(value: serde_json::Value) -> Result<serde_json::Value, PresentationError> {
    let arguments: PiEdit = decode(value, "edit")?;
    let edits = arguments
        .edits
        .into_iter()
        .map(|edit| serde_json::json!({"old_text": edit.old_text, "new_text": edit.new_text}))
        .collect::<Vec<_>>();
    Ok(serde_json::json!({"path": arguments.path, "edits": edits, "replace_all": false}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaudeRead {
    file_path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

fn claude_read(value: serde_json::Value) -> Result<serde_json::Value, PresentationError> {
    let a: ClaudeRead = decode(value, "Read")?;
    Ok(serde_json::json!({"path": a.file_path, "offset": a.offset, "limit": a.limit}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaudeWrite {
    file_path: String,
    content: String,
}

fn claude_write(value: serde_json::Value) -> Result<serde_json::Value, PresentationError> {
    let a: ClaudeWrite = decode(value, "Write")?;
    Ok(serde_json::json!({"path": a.file_path, "content": a.content}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaudeEdit {
    file_path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

fn claude_edit(value: serde_json::Value) -> Result<serde_json::Value, PresentationError> {
    let a: ClaudeEdit = decode(value, "Edit")?;
    Ok(serde_json::json!({
        "path": a.file_path,
        "edits": [{"old_text": a.old_string, "new_text": a.new_string}],
        "replace_all": a.replace_all
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaudeGrep {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    output_mode: Option<String>,
    #[serde(rename = "-B")]
    before: Option<usize>,
    #[serde(rename = "-A")]
    after: Option<usize>,
    #[serde(rename = "-C")]
    context_alias: Option<usize>,
    context: Option<usize>,
    #[serde(rename = "-n")]
    line_numbers: Option<bool>,
    #[serde(rename = "-i")]
    case_insensitive: Option<bool>,
    #[serde(rename = "type")]
    file_type: Option<String>,
    head_limit: Option<usize>,
    offset: Option<usize>,
    multiline: Option<bool>,
}

fn claude_grep(value: serde_json::Value) -> Result<serde_json::Value, PresentationError> {
    let a: ClaudeGrep = decode(value, "Grep")?;
    Ok(serde_json::json!({
        "pattern": a.pattern, "path": a.path, "glob": a.glob,
        "output_mode": a.output_mode, "before": a.before, "after": a.after,
        "context": a.context.or(a.context_alias), "line_numbers": a.line_numbers,
        "case_insensitive": a.case_insensitive, "file_type": a.file_type,
        "head_limit": a.head_limit, "offset": a.offset, "multiline": a.multiline
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaudeBash {
    command: String,
    timeout: Option<u64>,
    description: Option<String>,
}

fn claude_bash(value: serde_json::Value) -> Result<serde_json::Value, PresentationError> {
    let a: ClaudeBash = decode(value, "Bash")?;
    Ok(serde_json::json!({
        "command": a.command, "timeout_millis": a.timeout, "description": a.description
    }))
}

#[derive(Debug, Clone, Copy)]
struct CatCodec;

impl CommandCodec for CatCodec {
    fn decode(&self, text: &str) -> Result<serde_json::Value, PresentationError> {
        match ShellCommandCodec::decode(text)
            .map_err(|error| PresentationError::new(error.to_string()))?
        {
            ShellCommandAction::Read { path } => Ok(serde_json::json!({"path": path})),
            ShellCommandAction::Search { .. } => Err(PresentationError::new(
                "cat binding decoded a search command",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RgCodec;

impl CommandCodec for RgCodec {
    fn decode(&self, text: &str) -> Result<serde_json::Value, PresentationError> {
        match ShellCommandCodec::decode(text)
            .map_err(|error| PresentationError::new(error.to_string()))?
        {
            ShellCommandAction::Search { query } => {
                Ok(serde_json::json!({"pattern": query, "output_mode": "content"}))
            }
            ShellCommandAction::Read { .. } => {
                Err(PresentationError::new("rg binding decoded a read command"))
            }
        }
    }
}
