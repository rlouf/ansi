#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! A conversation-first coding agent with model-facing tool profiles.

use std::env;
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use crate::coding_agent::{CodingAgent, CodingAgentError, CodingStepOutcome};
use crate::coding_tools::FilesystemCodingTools;
use crate::model::{
    BearerToken, ModelConfigError, OpenAiChatCompletionsConfig, OpenAiChatCompletionsModel,
    ReasoningEffort,
};
use crate::model_profile::BuiltinModelProfile;

pub mod coding_agent;
pub mod coding_tools;
pub mod conversation;
pub mod model;
pub mod model_profile;
pub mod shell_command;

#[derive(Debug, Parser)]
#[command(
    name = "harness",
    version,
    about = "Runs the conversation-first coding agent"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Run(RunArgs),
}

#[derive(Debug, Args)]
struct RunArgs {
    #[arg(long)]
    task: String,
    #[arg(long)]
    base_url: String,
    #[arg(long)]
    model: String,
    #[arg(long, value_enum)]
    reasoning_effort: Option<ReasoningEffort>,
    #[arg(long, value_enum, default_value = "pi")]
    profile: BuiltinModelProfile,
    #[arg(long, default_value = "20")]
    max_turns: NonZeroUsize,
    #[arg(long)]
    bearer_token_env: Option<String>,
}

#[derive(Debug)]
enum CliError {
    Configuration(ModelConfigError),
    CodingAgent(CodingAgentError),
    CodingTools(std::io::Error),
    MissingBearerToken { name: String, message: String },
    MissingTerminalMessage,
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(error) => write!(formatter, "model configuration failed: {error}"),
            Self::CodingAgent(error) => error.fmt(formatter),
            Self::CodingTools(error) => write!(formatter, "coding tool setup failed: {error}"),
            Self::MissingBearerToken { name, message } => {
                write!(
                    formatter,
                    "could not read bearer token from {name}: {message}"
                )
            }
            Self::MissingTerminalMessage => {
                formatter.write_str("terminal assistant turn contained no text")
            }
        }
    }
}

impl Error for CliError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Configuration(error) => Some(error),
            Self::CodingAgent(error) => Some(error),
            Self::CodingTools(error) => Some(error),
            Self::MissingBearerToken { .. } | Self::MissingTerminalMessage => None,
        }
    }
}

impl From<ModelConfigError> for CliError {
    fn from(error: ModelConfigError) -> Self {
        Self::Configuration(error)
    }
}

impl From<CodingAgentError> for CliError {
    fn from(error: CodingAgentError) -> Self {
        Self::CodingAgent(error)
    }
}

/// Runs the packaged conversation agent with a selected model-facing profile.
///
/// The provider receives a profile-selected system prompt followed by native
/// user, assistant, and correlated tool-result messages. The default Pi
/// profile exposes `read`, `bash`, `edit`, and `write`.
///
/// # Examples
///
/// ```no_run
/// use std::process::ExitCode;
///
/// fn main() -> ExitCode {
///     harness::run_coding_cli()
/// }
/// ```
#[must_use]
pub fn run_coding_cli() -> ExitCode {
    let exit_code = match execute(Cli::parse()) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    };
    ExitCode::from(exit_code)
}

fn execute(cli: Cli) -> Result<u8, CliError> {
    match cli.command {
        Command::Run(args) => run(args),
    }
}

fn run(args: RunArgs) -> Result<u8, CliError> {
    let RunArgs {
        task,
        base_url,
        model,
        reasoning_effort,
        profile,
        max_turns,
        bearer_token_env,
    } = args;
    let mut config = OpenAiChatCompletionsConfig::new(base_url, model)?;
    if let Some(effort) = reasoning_effort {
        config = config.with_reasoning_effort(effort);
    }
    if let Some(name) = bearer_token_env {
        let value = env::var(&name).map_err(|error| CliError::MissingBearerToken {
            name,
            message: error.to_string(),
        })?;
        config = config.with_bearer_token(BearerToken::new(value)?);
    }
    let tools = FilesystemCodingTools::new(".").map_err(CliError::CodingTools)?;
    let model = OpenAiChatCompletionsModel::new(config);
    let mut agent = CodingAgent::with_profile(model, tools, task, profile.resolve())
        .map_err(CodingAgentError::from)?;

    for turn in 1..=max_turns.get() {
        match agent.step()? {
            CodingStepOutcome::Continue {
                tool_results,
                tool_errors,
            } => {
                let result_noun = if tool_results == 1 {
                    "tool result"
                } else {
                    "tool results"
                };
                let error_noun = if tool_errors == 1 { "error" } else { "errors" };
                eprintln!("turn {turn}: {tool_results} {result_noun} ({tool_errors} {error_noun})");
            }
            CodingStepOutcome::Finished { message_index } => {
                let Some(response) = agent.assistant_text(message_index) else {
                    return Err(CliError::MissingTerminalMessage);
                };
                println!("{response}");
                eprintln!("turn {turn}: complete");
                return Ok(0);
            }
        }
    }

    let turns = max_turns.get();
    let noun = if turns == 1 { "turn" } else { "turns" };
    eprintln!("turn limit reached after {turns} {noun}");
    Ok(2)
}
