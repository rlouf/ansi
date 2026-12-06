//! The agent every plain `ansi` session runs when the workspace declares
//! none. The runtime, the server, and the interactive frontend all name it,
//! so it lives beneath all three.

use ansi_manifest::{AgentSpec, parse_agent};

use ansi_interpreter::SessionError;
use ansi_interpreter::{InterpreterError, StepBudget};

/// Names the built-in agent every plain `ansi` session runs.
pub const INTERACTIVE_AGENT: &str = "interactive";
const DEFAULT_INSTRUCTIONS: &str = "You are a coding agent running inside an ANSI Plan 9 OS session. Nothing about how you approach the task or manage your working memory is prescribed for you; choose the most effective approach and finish with a concise final answer when done.";

/// Builds the built-in interactive agent. Skills are not part of its
/// instructions: every agent gets its skill catalog at invocation time, see
/// [`crate::instructions_with_skills`].
pub fn built_in_agent(
    instructions: Option<&str>,
    step_budget: StepBudget,
) -> Result<AgentSpec, InterpreterError> {
    let body = instructions
        .unwrap_or(DEFAULT_INSTRUCTIONS)
        .trim()
        .to_owned();
    let max_model_calls_line = match step_budget {
        StepBudget::Unlimited => String::new(),
        StepBudget::Limited(limit) => format!("max_model_calls: {}\n", limit.get()),
    };
    let source = format!(
        "---\nname: Interactive\ndescription: Answers a person in an ansi session.\nsession: shared\n{max_model_calls_line}retry:\n  max_attempts: 1\n---\n{body}\n"
    );
    parse_agent(INTERACTIVE_AGENT, source.as_bytes()).map_err(|error| {
        SessionError::io(format!("cannot build the interactive agent: {error}")).into()
    })
}
