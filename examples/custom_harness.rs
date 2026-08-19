//! Compiles one project function and profile into the standard harness CLI.

use std::error::Error;
use std::process::ExitCode;

use harness::Harness;
use harness::capability::opaque::{
    CapabilityContract, CapabilityId, CapabilitySetupError, OpaqueErrorCode, OpaqueFunction,
    OpaqueFunctionExecutor, OpaqueOutcome, SessionContext,
};
use harness::provider::model::ModelToolDefinition;
use harness::surface::presentation::StructuredTool;
use harness::surface::profile::{ModelProfile, pi};
use harness::world::filesystem::FilesystemProvider;

struct LookupTicket;

impl OpaqueFunction for LookupTicket {
    fn contract(&self) -> CapabilityContract {
        CapabilityContract::new(
            CapabilityId::new("project.lookup_ticket"),
            serde_json::json!({
                "type": "object",
                "properties": {"id": {"type": "string", "minLength": 1}},
                "required": ["id"],
                "additionalProperties": false
            }),
        )
    }

    fn start(
        &self,
        _context: &SessionContext,
    ) -> Result<Box<dyn OpaqueFunctionExecutor>, CapabilitySetupError> {
        Ok(Box::new(LookupTicketExecutor))
    }
}

struct LookupTicketExecutor;

impl OpaqueFunctionExecutor for LookupTicketExecutor {
    fn execute(&mut self, arguments: serde_json::Value) -> OpaqueOutcome {
        let Some(ticket_id) = arguments.get("id").and_then(serde_json::Value::as_str) else {
            return OpaqueOutcome::error(OpaqueErrorCode::InvalidArguments, "id is required");
        };
        OpaqueOutcome::success(format!("{ticket_id}: example ticket"))
    }
}

fn build_harness() -> Result<Harness, Box<dyn Error>> {
    let lookup = StructuredTool::new(
        CapabilityId::new("project.lookup_ticket"),
        ModelToolDefinition::new(
            "lookup_ticket",
            "Look up a project ticket by identifier.",
            LookupTicket.contract().canonical_parameters().clone(),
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
        .function(LookupTicket)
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
