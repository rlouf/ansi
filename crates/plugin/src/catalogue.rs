//! What a connected server offers: tool names and their input schemas.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::invocation::{ErrorCode, PluginError};
use crate::manifest::PluginManifest;

/// One tool as the server lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// The server's description of the tool.
    #[serde(default)]
    pub description: String,
    /// The draft 2020-12 JSON Schema of the tool's input object.
    pub input_schema: Value,
}

/// The tools a server listed, cached by the host and never shown to a model.
///
/// # Examples
///
/// ```
/// use ansi_plugin::{ToolCatalogue, ToolSpec};
/// use serde_json::json;
///
/// let mut catalogue = ToolCatalogue::default();
/// catalogue.insert("get_thread", ToolSpec {
///     description: String::new(),
///     input_schema: json!({"type": "object", "required": ["threadId"]}),
/// });
/// assert!(catalogue.get("get_thread").is_some());
/// assert_eq!(catalogue.names(), vec!["get_thread"]);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCatalogue {
    tools: BTreeMap<String, ToolSpec>,
}

impl ToolCatalogue {
    /// Adds or replaces one tool.
    pub fn insert(&mut self, name: impl Into<String>, spec: ToolSpec) {
        self.tools.insert(name.into(), spec);
    }

    /// Returns the tool with the given name.
    pub fn get(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.get(name)
    }

    /// Returns the tool names in sorted order.
    pub fn names(&self) -> Vec<&str> {
        let mut names = Vec::with_capacity(self.tools.len());
        for name in self.tools.keys() {
            names.push(name.as_str());
        }
        names
    }

    /// Checks that every tool the manifest maps onto is listed.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::ToolUnavailable`] naming the first command whose
    /// tool is missing.
    pub fn covers(&self, manifest: &PluginManifest) -> Result<(), PluginError> {
        for tool in manifest.tools.keys() {
            if self.tools.contains_key(tool) {
                continue;
            }
            return Err(PluginError::new(
                ErrorCode::ToolUnavailable,
                format!("{tool} is declared but the server does not list it"),
            ));
        }
        Ok(())
    }
}
