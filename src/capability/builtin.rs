//! Stable identities and contracts for tools backed by semantic world actions.

use schemars::{JsonSchema, schema_for};
use serde::Deserialize;

use crate::capability::{CapabilityId, ToolContract};
use crate::semantic::action::SearchOutput;

/// Identifies the canonical file-read tool contract.
pub const FS_READ: &str = "fs.read";
/// Identifies the canonical complete-file-write tool contract.
pub const FS_WRITE: &str = "fs.write";
/// Identifies the canonical exact-edit tool contract.
pub const FS_EDIT: &str = "fs.edit";
/// Identifies the canonical file-discovery tool contract.
pub const FS_GLOB: &str = "fs.glob";
/// Identifies the canonical content-search tool contract.
pub const FS_SEARCH: &str = "fs.search";
/// Identifies the canonical general-command tool contract.
pub const PROCESS_BASH: &str = "process.bash";

/// Returns the tool contracts that lower to filesystem-world actions.
#[must_use]
pub fn contracts() -> Vec<ToolContract> {
    vec![
        contract::<ReadArguments>(FS_READ),
        contract::<WriteArguments>(FS_WRITE),
        contract::<EditArguments>(FS_EDIT),
        contract::<GlobArguments>(FS_GLOB),
        contract::<SearchArguments>(FS_SEARCH),
        contract::<BashArguments>(PROCESS_BASH),
    ]
}

fn contract<T: JsonSchema>(id: &str) -> ToolContract {
    let parameters = serde_json::to_value(schema_for!(T))
        .expect("a generated JSON Schema is always serializable");
    ToolContract::new(CapabilityId::new(id), parameters)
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
    #[schemars(range(max = 100))]
    pub(crate) before: Option<usize>,
    #[schemars(range(max = 100))]
    pub(crate) after: Option<usize>,
    #[schemars(range(max = 100))]
    pub(crate) context: Option<usize>,
    #[serde(rename = "line_numbers")]
    pub(crate) _line_numbers: Option<bool>,
    pub(crate) case_insensitive: Option<bool>,
    pub(crate) file_type: Option<String>,
    #[schemars(range(min = 1, max = 10_000))]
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

    fn contract_by_id<'a>(contracts: &'a [ToolContract], id: &str) -> &'a ToolContract {
        for contract in contracts {
            if contract.id().as_str() == id {
                return contract;
            }
        }
        panic!("missing {id} contract");
    }

    #[test]
    fn generated_contracts_match_canonical_argument_decoders() {
        let contracts = contracts();
        for contract in &contracts {
            assert_eq!(
                contract.canonical_parameters()["additionalProperties"],
                false,
                "{} must reject fields its decoder rejects",
                contract.id().as_str()
            );
        }

        let read = contract_by_id(&contracts, FS_READ);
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

        let edit = contract_by_id(&contracts, FS_EDIT);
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
