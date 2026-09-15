//! Transport-independent tool permissions and input restrictions.

use crate::{Backend, CommandSpec, Permission};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Grants a permission class for inputs satisfying the accompanying JSON Schema.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolPolicy {
    /// Classifies the operation's effects.
    pub permission: Permission,
    /// Restricts inputs in addition to the server's own schema.
    #[serde(default = "unrestricted")]
    pub input_schema: Value,
}
fn unrestricted() -> Value {
    Value::Bool(true)
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ToolDocument {
    One(ToolPolicy),
    Several(Vec<ToolPolicy>),
}

pub(crate) fn legacy_policy(command: &CommandSpec) -> Option<(String, ToolPolicy)> {
    let Backend::Tool { tool, fixed } = &command.backend else {
        return None;
    };
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for (field, value) in fixed {
        properties.insert(field.clone(), json!({"const":value}));
        required.push(field.clone());
    }
    for argument in &command.args {
        let mut schema = json!({});
        if let Some(max) = argument.max {
            schema = json!({"type":"integer", "maximum":max});
            if argument.repeatable {
                schema = json!({"type":"array", "items":schema});
            }
        }
        properties.insert(argument.field.clone(), schema);
        if argument.required {
            required.push(argument.field.clone());
        }
    }
    Some((
        tool.clone(),
        ToolPolicy {
            permission: command.permission,
            input_schema: json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false}),
        },
    ))
}
