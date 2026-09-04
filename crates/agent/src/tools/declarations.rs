//! Declares the native capability vocabulary: the executor's workspace
//! tools and the web tool that lives here because it reaches the network.

use std::collections::BTreeMap;

use ansi_executor::{ModelPresentation, RetryContract, ToolDeclaration};
use serde_json::{json, Map, Value};

use crate::{ArgumentAdapter, Capability, DeliverySemantics, Presentation, ToolProfile};

/// Returns native capability declarations in canonical id order.
///
/// # Examples
///
/// ```
/// let capabilities = ansi_agent::native_capabilities();
/// assert_eq!(capabilities.first().unwrap().id.as_str(), "zeta.ast_grep");
/// ```
pub fn native_capabilities() -> Vec<Capability> {
    let mut capabilities = Vec::new();
    for declaration in ansi_executor::declarations() {
        capabilities.push(workspace_capability(declaration));
    }
    capabilities.push(
        capability(
            "zeta.web_search",
            "Search public pages. Set query to search. Set url to open a page. Set pattern to find page text.",
            object(json!({
                "type": "object",
                "additionalProperties": false,
                "oneOf": [
                    {
                        "required": ["query"],
                        "not": {"anyOf": [
                            {"required": ["url"]},
                            {"required": ["pattern"]},
                        ]},
                    },
                    {
                        "required": ["url"],
                        "not": {"required": ["pattern"]},
                    },
                    {"required": ["url", "pattern"]},
                ],
                "properties": {
                    "query": {
                        "type": "string",
                        "minLength": 1,
                        "description": "A self-contained public web search query.",
                    },
                    "url": {
                        "type": "string",
                        "minLength": 1,
                        "description": "A public page URL or a prior search result reference.",
                    },
                    "pattern": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Text to find in the page.",
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Line number to use when the page opens.",
                    },
                    "domains": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Domains to include in a search.",
                    },
                    "recency": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum age in days for search results.",
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 20,
                        "description": "Maximum stored source records.",
                    },
                },
            })),
            None,
        ),
    );
    capabilities.sort_by(|left, right| left.id.as_str().cmp(right.id.as_str()));
    capabilities
}

fn workspace_capability(declaration: ToolDeclaration) -> Capability {
    let ToolDeclaration {
        id,
        description,
        input_schema,
        retry,
        codex,
    } = declaration;
    let delivery_semantics = match retry {
        Some(RetryContract::IdempotentWithKey) => Some(DeliverySemantics::IdempotentWithKey),
        Some(RetryContract::UnsafeToRetry) => Some(DeliverySemantics::UnsafeToRetry),
        None => None,
    };
    let mut presentations = BTreeMap::new();
    if let Some(codex) = codex {
        presentations.insert(ToolProfile::Codex, presentation(codex));
    }
    Capability {
        id: id.parse().expect("workspace tool ids are valid"),
        description,
        input_schema,
        delivery_semantics,
        presentations,
    }
}

fn presentation(presentation: ModelPresentation) -> Presentation {
    let ModelPresentation {
        name,
        description,
        input_schema,
        renamed_field,
    } = presentation;
    let argument_adapter = match renamed_field {
        Some((from, to)) => ArgumentAdapter::RenameField { from, to },
        None => ArgumentAdapter::Identity,
    };
    Presentation {
        model_name: name,
        model_description: description,
        model_input_schema: input_schema,
        argument_adapter,
    }
}

fn capability(
    id: &str,
    description: &str,
    input_schema: Map<String, Value>,
    delivery_semantics: Option<DeliverySemantics>,
) -> Capability {
    Capability {
        id: id.parse().expect("native capability ids are valid"),
        description: description.to_owned(),
        input_schema,
        delivery_semantics,
        presentations: BTreeMap::new(),
    }
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(value) = value else {
        unreachable!("native capability schema must be an object")
    };
    value
}
