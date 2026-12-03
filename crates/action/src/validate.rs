//! JSON Schema input validation returning structured [`ActionError`]s.
//!
//! Host admission calls [`validate_input`] before persisting or executing any
//! governed action so invalid payloads fail locally with field-level messages
//! rather than leaking raw POSIX errnos or hitting remote servers.

use serde_json::Value;

use crate::{ActionError, ActionErrorCode};

/// Validates `input` against `schema` (JSON Schema draft-07 / 2020-12).
///
/// # Errors
///
/// Returns [`ActionError`] with [`ActionErrorCode::ValidationFailed`] when
/// `input` violates `schema`, or [`ActionErrorCode::Internal`] if `schema`
/// itself cannot be compiled.
pub fn validate_input(schema: &Value, input: &Value) -> Result<(), ActionError> {
    let validator = jsonschema::validator_for(schema).map_err(|error| {
        ActionError::new(
            ActionErrorCode::Internal,
            format!("invalid action input schema: {error}"),
            false,
        )
    })?;
    if let Err(error) = validator.validate(input) {
        let raw_path = error.instance_path.to_string();
        let field = if raw_path.is_empty() {
            None
        } else {
            Some(raw_path.trim_start_matches('/').replace('/', "."))
        };
        let message = match &field {
            Some(field) => format!("{field}: {error}"),
            None => error.to_string(),
        };
        return Err(ActionError::validation(message, field));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::validate_input;
    use crate::ActionErrorCode;

    #[test]
    fn accepts_valid_input_and_reports_field_on_violation() {
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["query"],
            "properties": {
                "query": { "type": "string", "minLength": 1 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 20 }
            }
        });
        assert!(validate_input(&schema, &json!({"query": "9P", "limit": 5})).is_ok());

        let missing = validate_input(&schema, &json!({})).unwrap_err();
        assert_eq!(missing.code, ActionErrorCode::ValidationFailed);

        let bad_limit = validate_input(&schema, &json!({"query": "9P", "limit": 99})).unwrap_err();
        assert_eq!(bad_limit.code, ActionErrorCode::ValidationFailed);
        assert_eq!(bad_limit.field.as_deref(), Some("limit"));
    }
}
