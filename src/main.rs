#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::process;

use clap::{Args, Parser, Subcommand};
use harness::actions::{ActionKind, Finish, FinishStatus};
use harness::compiler::UnconstrainedCompiler;
use harness::context::{ContextConfig, ObservationFormat, WorkspaceView};
use harness::harness::{
    AgentHarness, EpisodeSpec, HarnessError, InheritAllPolicy, StepOutcome, TraceEntry,
    TraceOutcome,
};
use harness::model::{
    ActionSurfaceProfile, BearerToken, ModelConfigError, ModelProfile, OpenAiChatCompletionsConfig,
    OpenAiChatCompletionsModel, ProfileIdentity,
};
use harness::workspace::{FilesystemWorkspace, WorkspaceError};

#[derive(Debug, Parser)]
#[command(
    name = "harness",
    version,
    about = "Runs the typed coding-agent harness"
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
    Workspace(WorkspaceError),
    Harness(HarnessError),
    MissingBearerToken { name: String, message: String },
    MissingTrace,
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(error) => write!(formatter, "model configuration failed: {error}"),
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

fn main() {
    let exit_code = match execute(Cli::parse()) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            1
        }
    };
    process::exit(exit_code);
}

fn execute(cli: Cli) -> Result<i32, CliError> {
    match cli.command {
        Command::Run(args) => run(args),
    }
}

fn run(args: RunArgs) -> Result<i32, CliError> {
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
    let policy = InheritAllPolicy::new(profile);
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

const fn finish_exit_code(status: FinishStatus) -> i32 {
    match status {
        FinishStatus::Fixed => 0,
        FinishStatus::NoChangeRequired => 0,
        FinishStatus::Blocked => 2,
    }
}
