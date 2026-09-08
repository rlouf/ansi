//! What a connected server offers: tool names and their input schemas.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::command::Backend;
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
/// assert!(catalogue.validate("get_thread", &json!({"threadId": "18c4"})).is_ok());
/// assert!(catalogue.validate("get_thread", &json!({})).is_err());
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

    /// Checks an input object against the tool's schema.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::ToolUnavailable`] when the server lists no such
    /// tool, and [`ErrorCode::InvalidArguments`] when the input does not
    /// satisfy its schema.
    pub fn validate(&self, tool: &str, input: &Value) -> Result<(), PluginError> {
        let Some(spec) = self.tools.get(tool) else {
            return Err(PluginError::new(
                ErrorCode::ToolUnavailable,
                format!("the connected server lists no tool named {tool}"),
            ));
        };
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&spec.input_schema)
            .map_err(|error| {
                PluginError::new(
                    ErrorCode::ConnectorUnavailable,
                    format!("the schema of {tool} is not valid: {error}"),
                )
            })?;
        if let Err(error) = validator.validate(input) {
            return Err(PluginError::new(
                ErrorCode::InvalidArguments,
                format!("{tool}: {error}"),
            ));
        }
        Ok(())
    }

    /// Checks that every tool the manifest maps onto is listed.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::ToolUnavailable`] naming the first command whose
    /// tool is missing.
    pub fn covers(&self, manifest: &PluginManifest) -> Result<(), PluginError> {
        for (name, command) in &manifest.commands {
            let Backend::Tool { tool, .. } = &command.backend else {
                continue;
            };
            if self.tools.contains_key(tool) {
                continue;
            }
            return Err(PluginError::new(
                ErrorCode::ToolUnavailable,
                format!("command {name} maps onto {tool}, which the server does not list"),
            ));
        }
        Ok(())
    }
}
