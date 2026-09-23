//! Checks tool arguments against capability schemas with stable, model-facing messages.

use jsonschema::error::ValidationErrorKind;
use serde_json::{Map, Value};

pub(super) struct SchemaViolation {
    location: String,
    pub(super) message: String,
}

pub(super) fn schema_error(value: &Value, schema: &Map<String, Value>) -> Option<String> {
    let violation = schema_violation(value, schema)?;
    if violation.location.is_empty() {
        Some(violation.message)
    } else {
        Some(format!(
            "{}: {}",
            violation.location.trim_start_matches('/'),
            violation.message,
        ))
    }
}

pub(super) fn schema_violation(
    value: &Value,
    schema: &Map<String, Value>,
) -> Option<SchemaViolation> {
    if schema.is_empty() {
        return None;
    }
    let schema = Value::Object(schema.clone());
    if !jsonschema::draft202012::meta::is_valid(&schema) {
        return None;
    }
    let validator = match jsonschema::draft202012::new(&schema) {
        Ok(validator) => validator,
        Err(_error) => return None,
    };
    let mut first: Option<SchemaViolation> = None;
    for error in validator.iter_errors(value) {
        let location = error.instance_path.to_string();
        let message = match &error.kind {
            ValidationErrorKind::Required { property } => {
                let property = property.as_str().unwrap_or("");
                format!("'{property}' is a required property")
            }
            _ => error.to_string(),
        };
        let violation = SchemaViolation { location, message };
        let replace = match &first {
            Some(first) => violation.location < first.location,
            None => true,
        };
        if replace {
            first = Some(violation);
        }
    }
    first
}

pub(super) fn stable_json_error(input: &str, error: &serde_json::Error) -> String {
    if error.classify() == serde_json::error::Category::Eof {
        let character = input.chars().count();
        let column = character + 1;
        return format!(
            "Expecting value: line {} column {column} (char {character})",
            error.line(),
        );
    }
    error.to_string()
}
