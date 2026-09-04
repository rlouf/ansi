//! Declares the workspace tools beside the code that performs them.
//!
//! A tool's schema, its result shape, and its implementation change
//! together, so they live in one crate. The agent crate turns these
//! declarations into the capabilities it offers a model.

use serde_json::{json, Map, Value};

use super::object;

/// Names how a workspace tool may be retried after an interrupted call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryContract {
    /// Re-running with the same key repeats no effect.
    IdempotentWithKey,
    /// An interrupted call has an unknown outcome and must not be re-run.
    UnsafeToRetry,
}

/// Presents one tool to a model family under the name and schema that
/// family was trained on.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelPresentation {
    /// Names the function the model sees.
    pub name: String,
    /// Explains the operation in the model's terms.
    pub description: String,
    /// Validates the model's arguments before they are renamed.
    pub input_schema: Map<String, Value>,
    /// Moves one model-facing field to the canonical field, as (from, to).
    pub renamed_field: Option<(String, String)>,
}

/// Declares one workspace tool: its canonical id, schema, retry contract,
/// and the presentation Codex models expect, when they expect one.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDeclaration {
    /// Carries the canonical provider-qualified identity.
    pub id: String,
    /// Explains the operation to a model.
    pub description: String,
    /// Validates canonical JSON arguments.
    pub input_schema: Map<String, Value>,
    /// States the retry contract for a side effect.
    pub retry: Option<RetryContract>,
    /// Presents the tool to Codex models under their trained name.
    pub codex: Option<ModelPresentation>,
}

impl ToolDeclaration {
    fn codex(mut self, presentation: ModelPresentation) -> Self {
        self.codex = Some(presentation);
        self
    }
}

/// Returns the workspace tool declarations in canonical id order.
///
/// # Examples
///
/// ```
/// let declarations = ansi_executor::declarations();
/// assert_eq!(declarations.first().unwrap().id, "zeta.ast_grep");
/// assert_eq!(declarations.last().unwrap().id, "zeta.write");
/// ```
pub fn declarations() -> Vec<ToolDeclaration> {
    vec![
        declare(
            "zeta.ast_grep",
            "Search code structurally with ast-grep. Use when looking for syntax patterns rather than plain text. Results include [path#tag] snapshot headers and numbered matched lines for grounded edits.",
            object(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["pattern", "lang"],
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "ast-grep structural pattern, such as 'subprocess.Popen($$$ARGS)'.",
                    },
                    "lang": {
                        "type": "string",
                        "description": "Language for ast-grep parsing, such as python, rust, typescript, or tsx.",
                    },
                    "path": {
                        "type": "string",
                        "description": "File or directory to search. Defaults to the current working directory.",
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum number of structural matches to return.",
                    },
                },
            })),
            None,
        ),
        declare(
            "zeta.bash",
            "Execute a shell command.",
            object(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["command"],
                "properties": {
                    "command": {"type": "string"},
                    "timeout": {
                        "type": "number",
                        "minimum": 1,
                        "maximum": 600.0,
                        "description": "Seconds before the command is killed (default 120).",
                    },
                },
            })),
            Some(RetryContract::UnsafeToRetry),
        )
        .codex(ModelPresentation {
            name: "exec_command".to_owned(),
            description: "Run a shell command.".to_owned(),
            input_schema: object(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["cmd"],
                "properties": {"cmd": {"type": "string"}},
            })),
            renamed_field: Some(("cmd".to_owned(), "command".to_owned())),
        }),
        declare(
            "zeta.edit",
            "Edit a file. Prefer tagged input from read: [path#tag] plus SWAP, DEL, INS.PRE, or INS.POST line operations.",
            object(json!({
                "type": "object",
                "additionalProperties": false,
                "anyOf": [
                    {"required": ["input"]},
                    {"required": ["location", "old", "new"]},
                ],
                "properties": {
                    "input": {"type": "string", "minLength": 1},
                    "location": {"type": "string", "minLength": 1},
                    "old": {"type": "string", "minLength": 1},
                    "new": {"type": "string"},
                },
            })),
            Some(RetryContract::IdempotentWithKey),
        ),
        declare(
            "zeta.grep",
            "Search file contents recursively. Use before read when looking for symbols, errors, strings, or definitions. Successful results include [path#tag] snapshot headers and numbered lines for grounded edits.",
            object(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["pattern"],
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Text or regular expression to search for.",
                    },
                    "path": {
                        "type": "string",
                        "description": "File or directory to search. Defaults to the current working directory.",
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum number of matching lines to return.",
                    },
                },
            })),
            None,
        ),
        declare(
            "zeta.ls",
            "List files with type and byte sizes.",
            object(json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": {"type": "string", "description": "Directory or file to list."},
                    "limit": {"type": "integer", "minimum": 1},
                    "recursive": {
                        "type": "boolean",
                        "description": "List descendants recursively instead of only direct children.",
                    },
                    "min_size_bytes": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Only include files at least this large. Directories are omitted when set.",
                    },
                    "exclude": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Path/name patterns to omit, such as .git or dist.",
                    },
                },
            })),
            None,
        ),
        declare(
            "zeta.patch",
            "Apply a patch to files.",
            object(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["patch"],
                "properties": {"patch": {"type": "string", "minLength": 1}},
            })),
            Some(RetryContract::IdempotentWithKey),
        )
        .codex(ModelPresentation {
            name: "apply_patch".to_owned(),
            description: "Apply a patch to files.".to_owned(),
            input_schema: object(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["patch"],
                "properties": {"patch": {"type": "string", "minLength": 1}},
            })),
            renamed_field: None,
        }),
        declare(
            "zeta.read",
            "Read a UTF-8 text file. Returns a [path#tag] snapshot header and numbered lines.",
            object(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Local file path.",
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Number of leading lines to skip (0-based).",
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum number of lines to return.",
                    },
                },
            })),
            None,
        ),
        declare(
            "zeta.write",
            "Write content to a file.",
            object(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "content"],
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
            })),
            Some(RetryContract::IdempotentWithKey),
        ),
    ]
}

fn declare(
    id: &str,
    description: &str,
    input_schema: Map<String, Value>,
    retry: Option<RetryContract>,
) -> ToolDeclaration {
    ToolDeclaration {
        id: id.to_owned(),
        description: description.to_owned(),
        input_schema,
        retry,
        codex: None,
    }
}
