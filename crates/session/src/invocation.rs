//! Where a turn is invoked from: a plain client, a shell with its history,
//! or a delegation, and what older records carried about external execution.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Retains external-execution metadata from older session records.
///
/// The runtime no longer delegates execution to the client. These fields remain
/// readable so existing sessions can resume with the runtime's current backend.
///
/// # Examples
///
/// ```
/// use ansi_session::invocation::ExternalExecution;
///
/// let execution = ExternalExecution {
///     instructions: "Commands run in the connected client's environment.".to_owned(),
/// };
/// ```
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalExecution {
    /// Stores the former client's execution instructions for historical inspection.
    pub instructions: String,
}

/// Pins execution and presentation policy to one submitted turn.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum InvocationContext {
    /// Uses the agent's declared tools and ordinary transcript presentation.
    Standalone {
        /// Preserves the resolved agent directory when the turn is queued.
        cwd: PathBuf,
    },
    /// Uses Bash-only actions and a final answer suitable for shell pipelines.
    Shell {
        /// Preserves the invoking shell's directory independently of the project.
        cwd: PathBuf,
        /// Delegates command execution to the connected client.
        #[serde(
            default,
            alias = "staged",
            deserialize_with = "deserialize_external_execution",
            skip_serializing_if = "Option::is_none"
        )]
        external_execution: Option<ExternalExecution>,
    },
    /// Runs an isolated child while retaining its explicit supervision lineage.
    #[serde(alias = "job")]
    Delegated {
        /// Keeps execution rooted in the child's snapshot.
        cwd: PathBuf,
        /// Makes admission facts atomic with the executable session message.
        #[serde(rename = "delegation", alias = "job")]
        child: Box<crate::delegation::Delegation>,
    },
}

fn deserialize_external_execution<'de, D>(
    deserializer: D,
) -> Result<Option<ExternalExecution>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredExecution {
        Policy(ExternalExecution),
        Legacy(bool),
    }
    match Option::<StoredExecution>::deserialize(deserializer)? {
        Some(StoredExecution::Policy(execution)) => Ok(Some(execution)),
        Some(StoredExecution::Legacy(true)) => Ok(Some(ExternalExecution {
            instructions: "Commands execute through the connected external client.".to_owned(),
        })),
        Some(StoredExecution::Legacy(false)) | None => Ok(None),
    }
}

impl InvocationContext {
    pub fn cwd(&self) -> &Path {
        match self {
            Self::Standalone { cwd } | Self::Shell { cwd, .. } | Self::Delegated { cwd, .. } => cwd,
        }
    }

    pub fn is_shell(&self) -> bool {
        match self {
            Self::Shell { .. } | Self::Delegated { .. } => true,
            Self::Standalone { .. } => false,
        }
    }

    pub fn external_execution(&self) -> Option<&ExternalExecution> {
        match self {
            Self::Shell {
                external_execution, ..
            } => external_execution.as_ref(),
            Self::Standalone { .. } | Self::Delegated { .. } => None,
        }
    }

    pub fn from_value(value: Option<&Value>) -> Result<Option<Self>, String> {
        let Some(value) = value else {
            return Ok(None);
        };
        let mut value = value.clone();
        if let Value::Object(fields) = &mut value {
            fields.remove("frontend_id");
            fields.remove("strict_filter");
        }
        let context: Self = serde_json::from_value(value)
            .map_err(|error| format!("invalid invocation context: {error}"))?;
        if !context.cwd().is_absolute() {
            return Err("invocation cwd must be absolute".to_owned());
        }
        Ok(Some(context))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn from_value_ignores_legacy_strict_filter_and_frontend_id() {
        let legacy = json!({
            "mode": "shell",
            "cwd": "/tmp",
            "strict_filter": true,
            "frontend_id": "legacy-frontend"
        });
        let parsed = InvocationContext::from_value(Some(&legacy))
            .expect("legacy shell invocation context must deserialize")
            .expect("value present");
        assert_eq!(
            parsed,
            InvocationContext::Shell {
                cwd: PathBuf::from("/tmp"),
                external_execution: None,
            }
        );

        let unknown = json!({
            "mode": "shell",
            "cwd": "/tmp",
            "unexpected_field": 1
        });
        assert!(InvocationContext::from_value(Some(&unknown)).is_err());
    }
}
