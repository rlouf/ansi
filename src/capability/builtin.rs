//! Stable identities and model-independent contracts for built-in capabilities.

use crate::capability::opaque::{CapabilityContract, CapabilityId};

/// Canonical file-read capability.
pub const FS_READ: &str = "fs.read";
/// Canonical complete-file write capability.
pub const FS_WRITE: &str = "fs.write";
/// Canonical exact-edit capability.
pub const FS_EDIT: &str = "fs.edit";
/// Canonical file-discovery capability.
pub const FS_GLOB: &str = "fs.glob";
/// Canonical content-search capability.
pub const FS_SEARCH: &str = "fs.search";
/// Canonical general-command capability.
pub const PROCESS_BASH: &str = "process.bash";

const MAX_READ_LINES: usize = 10_000;
const MAX_BASH_TIMEOUT_MILLIS: u64 = 600_000;

/// Returns the model-independent argument contracts implemented by the
/// filesystem world.
#[must_use]
pub fn contracts() -> Vec<CapabilityContract> {
    vec![
        contract(
            FS_READ,
            serde_json::json!({
                "type": "object", "properties": {
                    "path": {"type": "string"}, "offset": {"type": "integer", "minimum": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_READ_LINES}
                }, "required": ["path"], "additionalProperties": false
            }),
        ),
        contract(
            FS_WRITE,
            serde_json::json!({
                "type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["path", "content"], "additionalProperties": false
            }),
        ),
        contract(
            FS_EDIT,
            serde_json::json!({
                "type": "object", "properties": {
                    "path": {"type": "string"}, "edits": {"type": "array", "minItems": 1, "items": {
                        "type": "object", "properties": {
                            "old_text": {"type": "string", "minLength": 1}, "new_text": {"type": "string"}
                        }, "required": ["old_text", "new_text"], "additionalProperties": false
                    }}, "replace_all": {"type": "boolean", "default": false}
                }, "required": ["path", "edits"], "additionalProperties": false
            }),
        ),
        contract(
            FS_GLOB,
            serde_json::json!({
                "type": "object", "properties": {"pattern": {"type": "string"}, "path": {"type": "string"}},
                "required": ["pattern"], "additionalProperties": false
            }),
        ),
        contract(
            FS_SEARCH,
            serde_json::json!({
                "type": "object", "properties": {
                    "pattern": {"type": "string"}, "path": {"type": "string"}, "glob": {"type": "string"},
                    "output_mode": {"type": "string", "enum": ["content", "files_with_matches", "count"]},
                    "before": {"type": "integer", "minimum": 0}, "after": {"type": "integer", "minimum": 0},
                    "context": {"type": "integer", "minimum": 0}, "line_numbers": {"type": "boolean"},
                    "case_insensitive": {"type": "boolean"}, "file_type": {"type": "string"},
                    "head_limit": {"type": "integer", "minimum": 0}, "offset": {"type": "integer", "minimum": 0},
                    "multiline": {"type": "boolean"}
                }, "required": ["pattern"], "additionalProperties": false
            }),
        ),
        contract(
            PROCESS_BASH,
            serde_json::json!({
                "type": "object", "properties": {
                    "command": {"type": "string", "minLength": 1},
                    "timeout_millis": {"type": "integer", "minimum": 1, "maximum": MAX_BASH_TIMEOUT_MILLIS},
                    "description": {"type": "string"}
                }, "required": ["command"], "additionalProperties": false
            }),
        ),
    ]
}

fn contract(id: &str, parameters: serde_json::Value) -> CapabilityContract {
    CapabilityContract::new(CapabilityId::new(id), parameters)
}
