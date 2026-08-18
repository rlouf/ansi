#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! Provides a typed bootstrap harness for state-refined coding-agent actions.

use std::env;
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use crate::actions::{ActionKind, Finish, FinishStatus};
use crate::coding_agent::{CodingAgent, CodingAgentError, CodingStepOutcome};
use crate::coding_tools::FilesystemCodingTools;
use crate::compiler::UnconstrainedCompiler;
use crate::context::{ContextConfig, ObservationFormat, WorkspaceView};
use crate::harness::{
    AgentHarness, AgentPolicy, EpisodeSpec, HarnessError, StepOutcome, TraceEntry, TraceOutcome,
};
use crate::model::{
    ActionSurfaceProfile, BearerToken, ModelConfigError, ModelProfile, OpenAiChatCompletionsConfig,
    OpenAiChatCompletionsModel, ProfileIdentity,
};
use crate::workspace::{FilesystemWorkspace, WorkspaceError};

pub mod actions;
pub mod coding_agent;
pub mod coding_tools;
pub mod compiler;
pub mod context;
pub mod contract;
pub mod conversation;
pub mod executor;
pub mod harness;
pub mod knowledge;
pub mod model;
pub mod observations;
pub mod types;
pub mod workspace;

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
    Workspace(WorkspaceError),
    Harness(HarnessError),
    MissingBearerToken { name: String, message: String },
    MissingTrace,
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(error) => write!(formatter, "model configuration failed: {error}"),
            Self::CodingAgent(error) => error.fmt(formatter),
            Self::CodingTools(error) => write!(formatter, "coding tool setup failed: {error}"),
            Self::Workspace(error) => write!(formatter, "workspace setup failed: {error}"),
            Self::Harness(error) => error.fmt(formatter),
            Self::MissingBearerToken { name, message } => {
                write!(
                    formatter,
                    "could not read bearer token from {name}: {message}"
                )
            }
            Self::MissingTrace => formatter.write_str("harness step did not record a trace entry"),
        }
    }
}

impl Error for CliError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Configuration(error) => Some(error),
            Self::CodingAgent(error) => Some(error),
            Self::CodingTools(error) => Some(error),
            Self::Workspace(error) => Some(error),
            Self::Harness(error) => Some(error),
            Self::MissingBearerToken {
                name: _name,
                message: _message,
            } => None,
            Self::MissingTrace => None,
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

impl From<WorkspaceError> for CliError {
    fn from(error: WorkspaceError) -> Self {
        Self::Workspace(error)
    }
}

impl From<HarnessError> for CliError {
    fn from(error: HarnessError) -> Self {
        Self::Harness(error)
    }
}

/// Runs the standard command-line interface with one linked policy factory.
///
/// The factory receives the standard structured-tools profile and returns the
/// policy implementation used for the complete episode.
///
/// # Examples
///
/// ```no_run
/// use std::process::ExitCode;
///
/// use harness::harness::InheritAllPolicy;
///
/// fn main() -> ExitCode {
///     harness::run_cli(InheritAllPolicy::new)
/// }
/// ```
pub fn run_cli<P, F>(make_policy: F) -> ExitCode
where
    P: AgentPolicy,
    F: FnOnce(ModelProfile) -> P,
{
    let exit_code = match execute(Cli::parse(), make_policy) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    };
    ExitCode::from(exit_code)
}

/// Runs the packaged conversation-first agent with exactly six coding tools.
///
/// The provider receives a separate minimal system prompt followed by native
/// user, assistant, and correlated tool-result messages. The visible tools are
/// `Read`, `Write`, `Edit`, `Glob`, `Grep`, and `Bash`.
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
    let exit_code = match execute_coding(Cli::parse()) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    };
    ExitCode::from(exit_code)
}

fn execute_coding(cli: Cli) -> Result<u8, CliError> {
    match cli.command {
        Command::Run(args) => run_coding(args),
    }
}

fn run_coding(args: RunArgs) -> Result<u8, CliError> {
    let RunArgs {
        task,
        base_url,
        model,
        max_turns,
        bearer_token_env,
    } = args;
    let mut config = OpenAiChatCompletionsConfig::new(base_url, model)?;
    if let Some(name) = bearer_token_env {
        let value = env::var(&name).map_err(|error| CliError::MissingBearerToken {
            name,
            message: error.to_string(),
        })?;
        config = config.with_bearer_token(BearerToken::new(value)?);
    }
    let tools = FilesystemCodingTools::new(".").map_err(CliError::CodingTools)?;
    let model = OpenAiChatCompletionsModel::new(config);
    let mut agent = CodingAgent::new(model, tools, task).map_err(CodingAgentError::from)?;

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
                    return Err(CliError::MissingTrace);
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

fn execute<P, F>(cli: Cli, make_policy: F) -> Result<u8, CliError>
where
    P: AgentPolicy,
    F: FnOnce(ModelProfile) -> P,
{
    match cli.command {
        Command::Run(args) => run(args, make_policy),
    }
}

fn run<P, F>(args: RunArgs, make_policy: F) -> Result<u8, CliError>
where
    P: AgentPolicy,
    F: FnOnce(ModelProfile) -> P,
{
    let RunArgs {
        task,
        base_url,
        model,
        max_turns,
        bearer_token_env,
    } = args;
    let mut config = OpenAiChatCompletionsConfig::new(base_url, model)?;
    if let Some(name) = bearer_token_env {
        let value = env::var(&name).map_err(|error| CliError::MissingBearerToken {
            name,
            message: error.to_string(),
        })?;
        config = config.with_bearer_token(BearerToken::new(value)?);
    }
    let workspace = FilesystemWorkspace::new_editable(".")?;
    let model = OpenAiChatCompletionsModel::new(config);
    let profile = ModelProfile::new(
        ProfileIdentity::new("generic-tools"),
        ActionSurfaceProfile::StructuredJson,
    )
    .with_context(ContextConfig::new(
        WorkspaceView::TopLevel,
        8,
        ObservationFormat::NativeLike,
    ));
    let policy = make_policy(profile);
    let episode = EpisodeSpec::new(task);
    let mut harness = AgentHarness::new(
        workspace,
        model,
        UnconstrainedCompiler::new(),
        policy,
        episode,
    )
    .map_err(HarnessError::from)?;

    for turn in 1..=max_turns.get() {
        let outcome = harness.step()?;
        let Some(entry) = harness.trace().last() else {
            return Err(CliError::MissingTrace);
        };
        eprintln!("turn {turn}: {}", progress_name(entry));
        match outcome {
            StepOutcome::Continue => {}
            StepOutcome::Finished(finish) => {
                print_finish(&finish, turn);
                return Ok(finish_exit_code(finish.status));
            }
        }
    }

    let turns = max_turns.get();
    let noun = if turns == 1 { "turn" } else { "turns" };
    eprintln!("turn limit reached after {turns} {noun}");
    Ok(2)
}

fn progress_name(entry: &TraceEntry) -> &'static str {
    match &entry.outcome {
        TraceOutcome::PolicyFailure { error: _error } => "policy failure",
        TraceOutcome::RefinementFailure { error: _error } => "refinement failure",
        TraceOutcome::CompilerFailure { error: _error } => "compiler failure",
        TraceOutcome::ModelFailure { error: _error } => "model failure",
        TraceOutcome::LoweringFailure {
            output: _output,
            error: _error,
        } => "lowering failure",
        TraceOutcome::Action {
            selection,
            outcome: _outcome,
        } => match selection.action().kind() {
            ActionKind::Read => "read",
            ActionKind::Search => "search",
            ActionKind::Edit => "edit",
            ActionKind::RunTests => "run_tests",
            ActionKind::Finish => "finish",
        },
    }
}

fn print_finish(finish: &Finish, turns: usize) {
    println!("status: {}", finish_status_name(finish.status));
    println!("summary: {}", finish.summary);
    println!("turns: {turns}");
}

const fn finish_status_name(status: FinishStatus) -> &'static str {
    match status {
        FinishStatus::Fixed => "fixed",
        FinishStatus::NoChangeRequired => "no_change_required",
        FinishStatus::Blocked => "blocked",
    }
}

const fn finish_exit_code(status: FinishStatus) -> u8 {
    match status {
        FinishStatus::Fixed => 0,
        FinishStatus::NoChangeRequired => 0,
        FinishStatus::Blocked => 2,
    }
}
