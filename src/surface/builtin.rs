//! Model-facing schemas for the packaged profiles.

use crate::provider::model::ModelToolDefinition;

/// Claude Code compatibility tools in provider-visible order.
pub const CLAUDE_TOOL_NAMES: [&str; 6] = ["Read", "Write", "Edit", "Glob", "Grep", "Bash"];
/// Pi compatibility tools in provider-visible order.
pub const PI_TOOL_NAMES: [&str; 4] = ["read", "bash", "edit", "write"];

const MAX_READ_LINES: usize = 10_000;
const MAX_SEARCH_RESULTS: usize = 10_000;
const MAX_SEARCH_CONTEXT_LINES: usize = 100;
const MAX_BASH_TIMEOUT_MILLIS: u64 = 600_000;

/// Returns the six Claude Code-compatible provider definitions.
#[must_use]
pub fn claude_definitions() -> Vec<ModelToolDefinition> {
    vec![
        definition(
            "Read",
            "Read a UTF-8 file with line numbers. Read a file before overwriting or editing it. Example: {\"file_path\": \"src/main.rs\"}.",
            serde_json::json!({
                "type": "object", "properties": {
                    "file_path": {"type": "string"}, "offset": {"type": "integer", "minimum": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_READ_LINES}
                }, "required": ["file_path"], "additionalProperties": false
            }),
        ),
        definition(
            "Write",
            "Create a file or overwrite a file previously read in this conversation. Example: {\"file_path\": \"notes.md\", \"content\": \"# Notes\\n\"}.",
            serde_json::json!({
                "type": "object", "properties": {"file_path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["file_path", "content"], "additionalProperties": false
            }),
        ),
        definition(
            "Edit",
            "Replace an exact string in a file previously read. old_string must occur exactly once unless replace_all is true; include enough surrounding lines to make it unique. Example: {\"file_path\": \"src/main.rs\", \"old_string\": \"let x = 1;\", \"new_string\": \"let x = 2;\"}.",
            serde_json::json!({
                "type": "object", "properties": {
                    "file_path": {"type": "string"}, "old_string": {"type": "string", "minLength": 1},
                    "new_string": {"type": "string"}, "replace_all": {"type": "boolean", "default": false}
                }, "required": ["file_path", "old_string", "new_string"], "additionalProperties": false
            }),
        ),
        definition(
            "Glob",
            "Find files by glob pattern, returning at most 100 paths. Example: {\"pattern\": \"src/**/*.rs\"}.",
            serde_json::json!({
                "type": "object", "properties": {"pattern": {"type": "string"}, "path": {"type": "string"}},
                "required": ["pattern"], "additionalProperties": false
            }),
        ),
        definition(
            "Grep",
            "Find regular-expression matches in UTF-8 files. Example: {\"pattern\": \"fn main\", \"glob\": \"*.rs\"}.",
            serde_json::json!({
                "type": "object", "properties": {
                    "pattern": {"type": "string"}, "path": {"type": "string"}, "glob": {"type": "string"},
                    "output_mode": {"type": "string", "enum": ["content", "files_with_matches", "count"], "default": "files_with_matches"},
                    "-B": {"type": "integer", "minimum": 0, "maximum": MAX_SEARCH_CONTEXT_LINES},
                    "-A": {"type": "integer", "minimum": 0, "maximum": MAX_SEARCH_CONTEXT_LINES},
                    "-C": {"type": "integer", "minimum": 0, "maximum": MAX_SEARCH_CONTEXT_LINES},
                    "context": {"type": "integer", "minimum": 0, "maximum": MAX_SEARCH_CONTEXT_LINES},
                    "-n": {"type": "boolean"}, "-i": {"type": "boolean"}, "type": {"type": "string"},
                    "head_limit": {"type": "integer", "minimum": 1, "maximum": MAX_SEARCH_RESULTS},
                    "offset": {"type": "integer", "minimum": 0},
                    "multiline": {"type": "boolean"}
                }, "required": ["pattern"], "additionalProperties": false
            }),
        ),
        definition(
            "Bash",
            "Run a Bash command in the workspace and return bounded output and exit status.",
            serde_json::json!({
                "type": "object", "properties": {
                    "command": {"type": "string", "minLength": 1},
                    "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_BASH_TIMEOUT_MILLIS},
                    "description": {"type": "string"}
                }, "required": ["command"], "additionalProperties": false
            }),
        ),
    ]
}

/// Returns the four Pi-compatible provider definitions.
#[must_use]
pub fn pi_definitions() -> Vec<ModelToolDefinition> {
    vec![
        definition(
            "read",
            "Read a UTF-8 file with line numbers. Read a file before editing or overwriting it. Example: {\"path\": \"src/main.rs\"}.",
            serde_json::json!({
                "type": "object", "properties": {
                    "path": {"type": "string"}, "offset": {"type": "integer", "minimum": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_READ_LINES}
                }, "required": ["path"], "additionalProperties": false
            }),
        ),
        definition(
            "bash",
            "Execute a Bash command in the workspace with bounded output. Example: {\"command\": \"cargo test\"}.",
            serde_json::json!({
                "type": "object", "properties": {
                    "command": {"type": "string", "minLength": 1},
                    "timeout": {"type": "number", "exclusiveMinimum": 0, "maximum": MAX_BASH_TIMEOUT_MILLIS / 1_000}
                }, "required": ["command"], "additionalProperties": false
            }),
        ),
        definition(
            "edit",
            "Edit one file with one or more exact replacements applied atomically. Each oldText must occur exactly once; include surrounding lines to disambiguate. Example: {\"path\": \"src/main.rs\", \"edits\": [{\"oldText\": \"let x = 1;\", \"newText\": \"let x = 2;\"}]}.",
            serde_json::json!({
                "type": "object", "properties": {
                    "path": {"type": "string"},
                    "edits": {"type": "array", "minItems": 1, "items": {
                        "type": "object", "properties": {
                            "oldText": {"type": "string", "minLength": 1}, "newText": {"type": "string"}
                        }, "required": ["oldText", "newText"], "additionalProperties": false
                    }}
                }, "required": ["path", "edits"], "additionalProperties": false
            }),
        ),
        definition(
            "write",
            "Create a file or overwrite a file previously read. Example: {\"path\": \"notes.md\", \"content\": \"# Notes\\n\"}.",
            serde_json::json!({
                "type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["path", "content"], "additionalProperties": false
            }),
        ),
    ]
}

fn definition(name: &str, description: &str, parameters: serde_json::Value) -> ModelToolDefinition {
    ModelToolDefinition::new(name, description, parameters)
}
