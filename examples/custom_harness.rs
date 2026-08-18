//! Compiles one project function and profile into the standard harness CLI.

use std::error::Error;
use std::process::ExitCode;

use harness::Harness;
use harness::coding_tools::{ToolErrorCode, ToolExecution, ToolProvider};
use harness::conversation::ToolCall;
use harness::model::ModelToolDefinition;
use harness::model_profile::{ModelProfileConfig, ProfileIdentity};

struct ProjectTools;

impl ToolProvider for ProjectTools {
    fn definitions(&self) -> Vec<ModelToolDefinition> {
        vec![ModelToolDefinition::new(
            "lookup_ticket",
            "Look up a project ticket by identifier.",
            serde_json::json!({
                "type": "object",
                "properties": {"id": {"type": "string", "minLength": 1}},
                "required": ["id"],
                "additionalProperties": false
            }),
        )]
    }

    fn execute(&mut self, call: &ToolCall) -> ToolExecution {
        let ticket_id = serde_json::from_str::<serde_json::Value>(call.arguments_json())
            .ok()
            .and_then(|arguments| arguments["id"].as_str().map(str::to_owned));
        let Some(ticket_id) = ticket_id else {
            return ToolExecution::error(ToolErrorCode::InvalidArguments, "id is required");
        };
        ToolExecution::success(format!("{ticket_id}: example ticket"))
    }
}

fn build_harness() -> Result<Harness, Box<dyn Error>> {
    let profile = ModelProfileConfig::new(
        ProfileIdentity::new("project-agent"),
        ["read", "bash", "lookup_ticket"],
        "Use the compiled project and filesystem functions to complete the task.",
    )?;

    Ok(Harness::builder(".")
        .with_builtin_tools()
        .tool_provider(ProjectTools)
        .profile(profile)
        .default_profile("project-agent")
        .build()?)
}

fn main() -> ExitCode {
    match build_harness() {
        Ok(harness) => harness.run_cli(),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(1)
        }
    }
}
