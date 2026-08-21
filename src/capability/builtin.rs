//! Stable identities and model-independent definitions for built-in capabilities.

use schemars::{JsonSchema, schema_for};
use serde::Deserialize;

use crate::capability::{CapabilityDefinition, CapabilityId};
use crate::semantic::action::SearchOutput;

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

/// Returns the model-independent definitions implemented by the
/// filesystem world.
#[must_use]
pub fn definitions() -> Vec<CapabilityDefinition> {
    vec![
        definition::<ReadArguments>(FS_READ),
        definition::<WriteArguments>(FS_WRITE),
        definition::<EditArguments>(FS_EDIT),
        definition::<GlobArguments>(FS_GLOB),
        definition::<SearchArguments>(FS_SEARCH),
        definition::<BashArguments>(PROCESS_BASH),
    ]
}

fn definition<T: JsonSchema>(id: &str) -> CapabilityDefinition {
    let parameters = serde_json::to_value(schema_for!(T))
        .expect("a generated JSON Schema is always serializable");
    CapabilityDefinition::new(CapabilityId::new(id), parameters)
}

/// Canonical arguments for [`FS_READ`].
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadArguments {
    pub(crate) path: String,
    #[schemars(range(min = 1))]
    pub(crate) offset: Option<usize>,
    #[schemars(range(min = 1, max = 10_000))]
    pub(crate) limit: Option<usize>,
}

/// Canonical arguments for [`FS_WRITE`].
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteArguments {
    pub(crate) path: String,
    pub(crate) content: String,
}

/// Canonical arguments for [`FS_EDIT`].
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditArguments {
    pub(crate) path: String,
    #[schemars(length(min = 1))]
    pub(crate) edits: Vec<ExactEditArguments>,
    #[serde(default)]
    pub(crate) replace_all: bool,
}

/// One exact replacement in [`EditArguments`].
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExactEditArguments {
    #[schemars(length(min = 1))]
    pub(crate) old_text: String,
    pub(crate) new_text: String,
}

/// Canonical arguments for [`FS_GLOB`].
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GlobArguments {
    pub(crate) pattern: String,
    pub(crate) path: Option<String>,
}

/// Canonical arguments for [`FS_SEARCH`].
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchArguments {
    pub(crate) pattern: String,
    pub(crate) path: Option<String>,
    pub(crate) glob: Option<String>,
    pub(crate) output_mode: Option<SearchOutput>,
    pub(crate) before: Option<usize>,
    pub(crate) after: Option<usize>,
    pub(crate) context: Option<usize>,
    #[serde(rename = "line_numbers")]
    pub(crate) _line_numbers: Option<bool>,
    pub(crate) case_insensitive: Option<bool>,
    pub(crate) file_type: Option<String>,
    pub(crate) head_limit: Option<usize>,
    pub(crate) offset: Option<usize>,
    pub(crate) multiline: Option<bool>,
}

/// Canonical arguments for [`PROCESS_BASH`].
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BashArguments {
    #[schemars(length(min = 1))]
    pub(crate) command: String,
    #[schemars(range(min = 1, max = 600_000))]
    pub(crate) timeout_millis: Option<u64>,
    #[serde(rename = "description")]
    pub(crate) _description: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_definitions_match_canonical_argument_decoders() {
        let definitions = definitions();
        for definition in &definitions {
            assert_eq!(
                definition.canonical_parameters()["additionalProperties"],
                false,
                "{} must reject fields its decoder rejects",
                definition.id().as_str()
            );
        }

        let read = definitions
            .iter()
            .find(|definition| definition.id().as_str() == FS_READ)
            .expect("read definition");
        assert_eq!(
            read.canonical_parameters()["properties"]["limit"]["maximum"],
            10_000
        );
        assert!(
            serde_json::from_value::<ReadArguments>(serde_json::json!({
                "path": "src/lib.rs",
                "unknown": true
            }))
            .is_err()
        );

        let edit = definitions
            .iter()
            .find(|definition| definition.id().as_str() == FS_EDIT)
            .expect("edit definition");
        assert_eq!(
            edit.canonical_parameters()["properties"]["edits"]["minItems"],
            1
        );
        let decoded = serde_json::from_value::<EditArguments>(serde_json::json!({
            "path": "src/lib.rs",
            "edits": [{"old_text": "old", "new_text": "new"}]
        }))
        .expect("canonical edit arguments");
        assert!(!decoded.replace_all);
    }
}
