//! Compiles one project function and profile into the standard harness CLI.

use std::error::Error;
use std::process::ExitCode;

use harness::Harness;
use harness::coding_tools::FilesystemTools;
use harness::model::ModelToolDefinition;
use harness::model_profile::{ModelProfile, pi};
use harness::presentation::StructuredTool;
use harness::tool::{
    Function, FunctionExecutor, SessionContext, ToolContract, ToolErrorCode, ToolId, ToolOutcome,
    ToolSetupError,
};

struct LookupTicket;

impl Function for LookupTicket {
    fn contract(&self) -> ToolContract {
        ToolContract::new(
            ToolId::new("project.lookup_ticket"),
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
    ) -> Result<Box<dyn FunctionExecutor>, ToolSetupError> {
        Ok(Box::new(LookupTicketExecutor))
    }
}

struct LookupTicketExecutor;

impl FunctionExecutor for LookupTicketExecutor {
    fn execute(&mut self, arguments: serde_json::Value) -> ToolOutcome {
        let Some(ticket_id) = arguments.get("id").and_then(serde_json::Value::as_str) else {
            return ToolOutcome::error(ToolErrorCode::InvalidArguments, "id is required");
        };
        ToolOutcome::success(format!("{ticket_id}: example ticket"))
    }
}

fn build_harness() -> Result<Harness, Box<dyn Error>> {
    let lookup = StructuredTool::new(
        ToolId::new("project.lookup_ticket"),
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
        .provider(FilesystemTools)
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
