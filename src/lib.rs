#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! A conversation-first coding agent with model-facing tool profiles.

use std::env;
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::process::ExitCode;

use clap::builder::PossibleValuesParser;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::coding_agent::{CodingAgentError, CodingStepOutcome};
use crate::harness::HarnessError;
use crate::model::{
    BearerToken, ModelConfigError, OpenAiChatCompletionsConfig, OpenAiChatCompletionsModel,
    ReasoningEffort,
};

pub use crate::harness::{Harness, HarnessBuilder, HarnessSession, SessionTools};
pub use crate::surface::compiler::{
    ActionCompiler, CompileError, CompiledSurface, ConstraintMode, DotTxtCompiler,
    StaticSchemaCompiler, UnconstrainedCompiler,
};

pub mod action;
pub mod coding_agent;
pub mod coding_tools;
pub mod contract;
pub mod conversation;
pub mod harness;
pub mod knowledge;
pub mod model;
pub mod model_profile;
pub mod observation;
pub mod presentation;
pub mod provider;
pub mod refs;
pub mod runtime;
pub mod semantic;
pub mod shell_command;
pub mod surface;
pub mod tool;
pub mod world;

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
    #[arg(long, value_enum, default_value = "unconstrained")]
    constraints: ConstraintMode,
    #[arg(
        long,
        help = "Compiled profile identity; defaults to the harness default"
    )]
    profile: Option<String>,
    #[arg(long, default_value = "20")]
    max_turns: NonZeroUsize,
    #[arg(long)]
    bearer_token_env: Option<String>,
}

#[derive(Debug)]
enum CliError {
    Configuration(ModelConfigError),
    CodingAgent(CodingAgentError),
    Harness(HarnessError),
    MissingBearerToken { name: String, message: String },
    MissingTerminalMessage,
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(error) => write!(formatter, "model configuration failed: {error}"),
            Self::CodingAgent(error) => error.fmt(formatter),
            Self::Harness(error) => error.fmt(formatter),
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
            Self::Harness(error) => Some(error),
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

impl From<HarnessError> for CliError {
    fn from(error: HarnessError) -> Self {
        Self::Harness(error)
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
    let harness = match Harness::builtin() {
        Ok(harness) => harness,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(1);
        }
    };
    run_coding_cli_with(harness)
}

/// Runs the standard CLI using statically composed tools and profiles.
#[must_use]
pub fn run_coding_cli_with(harness: Harness) -> ExitCode {
    let profile_names = harness
        .profile_selectors()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let default_profile = harness.default_profile().map(str::to_owned);
    let command = Cli::command().mut_subcommand("run", |command| {
        command.mut_arg("profile", |argument| {
            let argument = argument
                .value_parser(PossibleValuesParser::new(profile_names))
                .required(default_profile.is_none());
            match &default_profile {
                Some(default) => {
                    argument.help(format!("Compiled profile identity [default: {default}]"))
                }
                None => argument.help("Compiled profile identity (required by this harness)"),
            }
        })
    });
    let matches = command.get_matches();
    let cli = Cli::from_arg_matches(&matches).expect("clap matches must decode into the CLI");
    let exit_code = match execute(cli, harness) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    };
    ExitCode::from(exit_code)
}

fn execute(cli: Cli, harness: Harness) -> Result<u8, CliError> {
    match cli.command {
        Command::Run(args) => run(args, harness),
    }
}

fn run(args: RunArgs, harness: Harness) -> Result<u8, CliError> {
    let RunArgs {
        task,
        base_url,
        model,
        reasoning_effort,
        constraints,
        profile,
        max_turns,
        bearer_token_env,
    } = args;
    let session = harness.session(".", profile.as_deref())?;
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
    let model = OpenAiChatCompletionsModel::new(config);
    let agent = session
        .into_agent(model, task)
        .map_err(CodingAgentError::from)?;
    let mut agent = match constraints {
        ConstraintMode::Unconstrained => agent.with_compiler(UnconstrainedCompiler::new()),
        ConstraintMode::Static => agent.with_compiler(StaticSchemaCompiler::new()),
        ConstraintMode::Dynamic => agent.with_compiler(DotTxtCompiler::new()),
    };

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
