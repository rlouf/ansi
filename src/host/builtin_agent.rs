//! The agent every plain `ansi` session runs when the workspace declares
//! none. The runtime, the server, and the interactive frontend all name it,
//! so it lives beneath all three.

use ansi_manifest::{AgentSpec, parse_agent};

use crate::interpreter::SessionError;
use crate::interpreter::{InterpreterError, StepBudget};

/// Names the built-in agent every plain `ansi` session runs.
pub const INTERACTIVE_AGENT: &str = "interactive";
const DEFAULT_INSTRUCTIONS: &str = "You are an expert coding assistant working inside ansi, an interactive session in the user's workspace. Use the tools to read, search, edit, and run things rather than guessing. Read a file before editing it. Keep working until the task is complete, then finish with a concise summary and the checks you ran.";

/// Builds the built-in interactive agent. Skills are not part of its
/// instructions: every agent gets its skill catalog at invocation time, see
/// [`crate::host::instructions_with_skills`].
pub(crate) fn built_in_agent(
    instructions: Option<&str>,
    step_budget: StepBudget,
) -> Result<AgentSpec, InterpreterError> {
    let body = instructions
        .unwrap_or(DEFAULT_INSTRUCTIONS)
        .trim()
        .to_owned();
    let max_model_calls = match step_budget {
        StepBudget::Unlimited => usize::MAX,
        StepBudget::Limited(limit) => limit.get(),
    };
    let source = format!(
        "---\nname: Interactive\ndescription: Answers a person in an ansi session.\nsession: shared\nmax_model_calls: {max_model_calls}\nretry:\n  max_attempts: 1\n---\n{body}\n"
    );
    parse_agent(INTERACTIVE_AGENT, source.as_bytes()).map_err(|error| {
        SessionError::io(format!("cannot build the interactive agent: {error}")).into()
    })
}
