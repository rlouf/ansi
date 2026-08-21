//! Compiles one project capability and profile into the standard ansi CLI.

use std::error::Error;
use std::process::ExitCode;

use ansi::Harness;
use ansi::capability::{
    Capability, CapabilityDefinition, CapabilityErrorCode, CapabilityId, CapabilityOutcome,
    SessionContext,
};
use ansi::provider::model::ModelToolDefinition;
use ansi::surface::presentation::StructuredTool;
use ansi::surface::profile::{ModelProfile, pi};
use ansi::world::filesystem::FilesystemProvider;

struct LookupTicket;

impl Capability for LookupTicket {
    fn definition(&self) -> CapabilityDefinition {
        CapabilityDefinition::new(
            CapabilityId::new("project.lookup_ticket"),
            serde_json::json!({
                "type": "object",
                "properties": {"id": {"type": "string", "minLength": 1}},
                "required": ["id"],
                "additionalProperties": false
            }),
        )
    }

    fn execute(
        &self,
        _context: &SessionContext,
        arguments: serde_json::Value,
    ) -> CapabilityOutcome {
        let Some(ticket_id) = arguments.get("id").and_then(serde_json::Value::as_str) else {
            return CapabilityOutcome::error(
                CapabilityErrorCode::InvalidArguments,
                "id is required",
            );
        };
        CapabilityOutcome::success(format!("{ticket_id}: example ticket"))
    }
}

fn build_harness() -> Result<Harness, Box<dyn Error>> {
    let lookup = StructuredTool::new(
        CapabilityId::new("project.lookup_ticket"),
        ModelToolDefinition::new(
            "lookup_ticket",
            "Look up a project ticket by identifier.",
            LookupTicket.definition().canonical_parameters().clone(),
        ),
    );
    let profile = ModelProfile::new(
        "project-agent",
        "Use the compiled project and filesystem functions to complete the task.",
    )
    .bind(pi::read())
    .bind(pi::bash())
    .bind(lookup);

    Ok(Harness::builder()
        .provider(FilesystemProvider)
        .capability(LookupTicket)
        .profile(profile)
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
