#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! An interactive interpreter for coding agents with knowledge-derived actions.

use std::env;
use std::error::Error;
use std::fmt;
use std::io::{self, IsTerminal, Read as _, Write as _};
use std::num::NonZeroUsize;
use std::process::ExitCode;

use clap::builder::PossibleValuesParser;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use clap_complete::Shell;

use crate::provider::model::{
    BearerToken, ModelConfigError, OpenAiChatCompletionsConfig, OpenAiChatCompletionsModel,
    ReasoningEffort,
};
use crate::repl::{
    AnsiAgentBackend, BackendAction, OutputStyle, ReplBackend, ReplBackendError, ReplEvent,
    ReplInput, ReplOutput, ReplRenderer, ReplSession, TerminalRepl,
};
use crate::runtime::agent::{CodingAgentError, CodingStepOutcome};
use crate::runtime::harness::HarnessError;

pub use crate::runtime::harness::{Harness, HarnessBuilder, HarnessSession, SessionEnvironment};
pub use crate::surface::compiler::{
    ActionCompiler, CompileError, CompiledSurface, ConstraintMode, DotTxtCompiler,
    StaticSchemaCompiler, UnconstrainedCompiler,
};

pub mod capability;
pub mod provider;
pub mod repl;
pub mod runtime;
pub mod semantic;
pub mod surface;
pub mod world;

#[derive(Debug, Parser)]
#[command(
    name = "ansi",
    version,
    about = "Interprets interactive or one-shot coding-agent sessions",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    direct: DirectReplArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    Run(RunArgs),
    Repl(ReplArgs),
    Completions(CompletionArgs),
}

#[derive(Debug, Args)]
struct RunArgs {
    #[arg(long)]
    task: String,
    #[command(flatten)]
    model: ModelArgs,
    #[arg(long, default_value = "20")]
    max_turns: NonZeroUsize,
}

#[derive(Debug, Args)]
struct ReplArgs {
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,
    #[command(flatten)]
    model: ModelArgs,
    #[arg(long, default_value = "20")]
    max_turns: NonZeroUsize,
    #[arg(long, help = "Explicit CBOR file used to persist named REPL sessions")]
    session_store: Option<std::path::PathBuf>,
    #[arg(long, help = "Emit newline-delimited structured events")]
    json: bool,
}

#[derive(Debug, Args)]
struct DirectReplArgs {
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,
    #[arg(long, env = "ANSI_BASE_URL")]
    base_url: Option<String>,
    #[arg(long, env = "ANSI_MODEL")]
    model: Option<String>,
    #[arg(long, value_enum)]
    reasoning_effort: Option<ReasoningEffort>,
    #[arg(long, value_enum, default_value = "unconstrained")]
    constraints: ConstraintMode,
    #[arg(long, help = "Compiled profile identity; defaults to the ansi default")]
    profile: Option<String>,
    #[arg(long)]
    bearer_token_env: Option<String>,
    #[arg(long, default_value = "20")]
    max_turns: NonZeroUsize,
    #[arg(long, help = "Explicit CBOR file used to persist named REPL sessions")]
    session_store: Option<std::path::PathBuf>,
    #[arg(long, help = "Emit newline-delimited structured events")]
    json: bool,
}

#[derive(Debug, Args)]
struct CompletionArgs {
    #[arg(value_enum)]
    shell: Shell,
}

impl DirectReplArgs {
    fn into_repl(self) -> Result<ReplArgs, CliError> {
        let Some(base_url) = self.base_url else {
            return Err(CliError::Usage {
                message: "--base-url or ANSI_BASE_URL is required".to_owned(),
            });
        };
        let Some(model) = self.model else {
            return Err(CliError::Usage {
                message: "--model or ANSI_MODEL is required".to_owned(),
            });
        };
        Ok(ReplArgs {
            prompt: self.prompt,
            model: ModelArgs {
                base_url,
                model,
                reasoning_effort: self.reasoning_effort,
                constraints: self.constraints,
                profile: self.profile,
                bearer_token_env: self.bearer_token_env,
            },
            max_turns: self.max_turns,
            session_store: self.session_store,
            json: self.json,
        })
    }
}

#[derive(Debug, Args)]
struct ModelArgs {
    #[arg(long, env = "ANSI_BASE_URL")]
    base_url: String,
    #[arg(long, env = "ANSI_MODEL")]
    model: String,
    #[arg(long, value_enum)]
    reasoning_effort: Option<ReasoningEffort>,
    #[arg(long, value_enum, default_value = "unconstrained")]
    constraints: ConstraintMode,
    #[arg(long, help = "Compiled profile identity; defaults to the ansi default")]
    profile: Option<String>,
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
    Io { message: String },
    Usage { message: String },
}

enum ReplCliOutput {
    Human(ReplRenderer<io::Stdout>),
    Raw { assistant: String },
    Json,
}

impl ReplCliOutput {
    fn new(turn: u64, json: bool) -> Self {
        if json {
            return Self::Json;
        }
        let stdout = io::stdout();
        if stdout.is_terminal() {
            let style = OutputStyle::detect(&stdout);
            return Self::Human(ReplRenderer::new(stdout, turn, style));
        }
        Self::Raw {
            assistant: String::new(),
        }
    }

    fn is_human(&self) -> bool {
        match self {
            Self::Human(_renderer) => true,
            Self::Raw {
                assistant: _assistant,
            } => false,
            Self::Json => false,
        }
    }

    fn set_turn(&mut self, turn: u64) -> io::Result<()> {
        match self {
            Self::Human(renderer) => renderer.set_turn(turn),
            Self::Raw {
                assistant: _assistant,
            } => Ok(()),
            Self::Json => Ok(()),
        }
    }

    fn render(&mut self, output: &ReplOutput) -> io::Result<()> {
        match self {
            Self::Human(renderer) => renderer.render(output),
            Self::Raw { assistant } => {
                match output {
                    ReplOutput::AssistantText(text) => {
                        assistant.clear();
                        assistant.push_str(text);
                    }
                    ReplOutput::AssistantDelta(text) => assistant.push_str(text),
                    ReplOutput::ShellCommand(command) => {
                        assistant.clear();
                        eprintln!("$ {command}");
                    }
                    ReplOutput::CommandOutput(output) => eprintln!("{output}"),
                    ReplOutput::FileEdited(path) => {
                        assistant.clear();
                        eprintln!("> edited {}", path.display());
                    }
                    ReplOutput::Status(status) => {
                        assistant.clear();
                        eprintln!("{status}");
                    }
                    ReplOutput::Notice(notice) => eprintln!("{notice}"),
                    ReplOutput::Error(error) => eprintln!("error: {error}"),
                }
                Ok(())
            }
            Self::Json => {
                let output = serde_json::to_string(output)
                    .map_err(|error| io::Error::other(error.to_string()))?;
                let mut stdout = io::stdout().lock();
                writeln!(stdout, "{output}")?;
                stdout.flush()
            }
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        match self {
            Self::Human(renderer) => renderer.flush(),
            Self::Raw { assistant } => {
                let mut stdout = io::stdout().lock();
                stdout.write_all(assistant.as_bytes())?;
                if !assistant.is_empty() && !assistant.ends_with('\n') {
                    stdout.write_all(b"\n")?;
                }
                stdout.flush()
            }
            Self::Json => io::stdout().flush(),
        }
    }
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
            Self::Io { message } => write!(formatter, "terminal I/O failed: {message}"),
            Self::Usage { message } => formatter.write_str(message),
        }
    }
}

impl Error for CliError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Configuration(error) => Some(error),
            Self::CodingAgent(error) => Some(error),
            Self::Harness(error) => Some(error),
            Self::MissingBearerToken { .. }
            | Self::MissingTerminalMessage
            | Self::Io { .. }
            | Self::Usage { .. } => None,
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

impl From<io::Error> for CliError {
    fn from(error: io::Error) -> Self {
        Self::Io {
            message: error.to_string(),
        }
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
///     ansi::run_coding_cli()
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
    let command = Cli::command()
        .mut_arg("profile", |argument| {
            let argument = argument
                .value_parser(PossibleValuesParser::new(profile_names.clone()))
                .required(default_profile.is_none());
            match &default_profile {
                Some(default) => {
                    argument.help(format!("Compiled profile identity [default: {default}]"))
                }
                None => argument.help("Compiled profile identity (required by this ansi build)"),
            }
        })
        .mut_subcommand("run", |command| {
            command.mut_arg("profile", |argument| {
                let argument = argument
                    .value_parser(PossibleValuesParser::new(profile_names.clone()))
                    .required(default_profile.is_none());
                match &default_profile {
                    Some(default) => {
                        argument.help(format!("Compiled profile identity [default: {default}]"))
                    }
                    None => {
                        argument.help("Compiled profile identity (required by this ansi build)")
                    }
                }
            })
        })
        .mut_subcommand("repl", |command| {
            command.mut_arg("profile", |argument| {
                let argument = argument
                    .value_parser(PossibleValuesParser::new(profile_names.clone()))
                    .required(default_profile.is_none());
                match &default_profile {
                    Some(default) => {
                        argument.help(format!("Compiled profile identity [default: {default}]"))
                    }
                    None => {
                        argument.help("Compiled profile identity (required by this ansi build)")
                    }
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
        Some(Command::Run(args)) => run(args, harness),
        Some(Command::Repl(args)) => repl(args, harness),
        Some(Command::Completions(args)) => {
            let mut command = Cli::command();
            let mut completion = Vec::new();
            clap_complete::generate(args.shell, &mut command, "ansi", &mut completion);
            if let Err(error) = io::stdout().write_all(&completion)
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(CliError::Io {
                    message: error.to_string(),
                });
            }
            Ok(0)
        }
        None => repl(cli.direct.into_repl()?, harness),
    }
}

fn run(args: RunArgs, harness: Harness) -> Result<u8, CliError> {
    let RunArgs {
        task,
        model,
        max_turns,
    } = args;
    let ModelArgs {
        base_url,
        model,
        reasoning_effort,
        constraints,
        profile,
        bearer_token_env,
    } = model;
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

fn repl(args: ReplArgs, harness: Harness) -> Result<u8, CliError> {
    let ReplArgs {
        prompt,
        model,
        max_turns,
        session_store,
        json,
    } = args;
    let ModelArgs {
        base_url,
        model,
        reasoning_effort,
        constraints,
        profile,
        bearer_token_env,
    } = model;
    let session = harness.session(".", profile.as_deref())?;
    let workspace_root = session.workspace_root().to_path_buf();
    let header = format!("{} · {model}", session.workspace_root().display());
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
    let session_config = config.clone();
    let model = OpenAiChatCompletionsModel::new(config);
    let agent = session.into_interactive_agent(model);
    let agent = match constraints {
        ConstraintMode::Unconstrained => agent.with_compiler(UnconstrainedCompiler::new()),
        ConstraintMode::Static => agent.with_compiler(StaticSchemaCompiler::new()),
        ConstraintMode::Dynamic => agent.with_compiler(DotTxtCompiler::new()),
    };
    let factory_profile = profile.clone();
    let backend = AnsiAgentBackend::with_session_factory(agent, max_turns, move || {
        let session = harness
            .session(&workspace_root, factory_profile.as_deref())
            .map_err(|error| error.to_string())?;
        let model = OpenAiChatCompletionsModel::new(session_config.clone());
        let agent = session.into_interactive_agent(model);
        let agent = match constraints {
            ConstraintMode::Unconstrained => agent.with_compiler(UnconstrainedCompiler::new()),
            ConstraintMode::Static => agent.with_compiler(StaticSchemaCompiler::new()),
            ConstraintMode::Dynamic => agent.with_compiler(DotTxtCompiler::new()),
        };
        Ok(agent)
    });
    let mut backend = match session_store {
        Some(path) => backend
            .with_session_store(path)
            .map_err(|error| CliError::Io {
                message: error.to_string(),
            })?,
        None => backend,
    };
    let _signal =
        signal_hook::flag::register(signal_hook::consts::SIGINT, backend.cancellation_flag())
            .map_err(|error| CliError::Io {
                message: format!("could not install cancellation handler: {error}"),
            })?;
    let mut session = ReplSession::new(header, backend.session_name(), backend.next_turn());
    let mut output = ReplCliOutput::new(session.next_turn(), json);

    if let Some(prompt) = prompt {
        let display_prompt = prompt.clone();
        let prompt = compose_one_shot_prompt(prompt)?;
        if output.is_human() {
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{}\n", session.display_header())?;
            writeln!(stdout, "{} │ {display_prompt}", session.next_turn())?;
            stdout.flush()?;
        }
        let action = submit_repl_input(
            &mut backend,
            ReplInput::Text(prompt),
            Some(session.next_turn()),
            session.next_turn(),
            &mut output,
        )?;
        session.set_next_turn(backend.next_turn());
        let exit_code = match action {
            Ok(BackendAction::Continue) => 0,
            Ok(BackendAction::SessionChanged(_name)) => 0,
            Ok(BackendAction::Quit) => 0,
            Err(error) => {
                output.render(&ReplOutput::Error(error.to_string()))?;
                1
            }
        };
        output.finish()?;
        return Ok(exit_code);
    }

    let mut terminal = TerminalRepl::new();

    loop {
        let event = terminal
            .read_event(&session)
            .map_err(|error| CliError::Io {
                message: error.to_string(),
            })?;
        match event {
            ReplEvent::Submitted(submission) => {
                let turn = submission.turn();
                let action = submit_repl_input(
                    &mut backend,
                    submission.into_input(),
                    turn,
                    session.next_turn(),
                    &mut output,
                )?;
                session.set_next_turn(backend.next_turn());
                match action {
                    Ok(BackendAction::Continue) => {}
                    Ok(BackendAction::Quit) => break,
                    Ok(BackendAction::SessionChanged(name)) => {
                        session.set_session_name(name);
                    }
                    Err(error) => output.render(&ReplOutput::Error(error.to_string()))?,
                }
            }
            ReplEvent::InputCancelled => {}
            ReplEvent::CancelRequested => {
                backend.cancel();
                output.render(&ReplOutput::Status("cancellation requested".to_owned()))?;
            }
            ReplEvent::QuitRequested => break,
            ReplEvent::ParseError(error) => {
                output.render(&ReplOutput::Error(error.to_string()))?;
            }
        }
    }
    output.finish()?;
    Ok(0)
}

fn compose_one_shot_prompt(instruction: String) -> Result<String, CliError> {
    if io::stdin().is_terminal() {
        return Ok(instruction);
    }
    let mut context = String::new();
    io::stdin()
        .read_to_string(&mut context)
        .map_err(|error| CliError::Io {
            message: error.to_string(),
        })?;
    if context.is_empty() {
        return Ok(instruction);
    }
    Ok(format!("{instruction}\n\nInput from stdin:\n{context}"))
}

fn submit_repl_input<B>(
    backend: &mut B,
    input: ReplInput,
    turn: Option<u64>,
    fallback_turn: u64,
    output: &mut ReplCliOutput,
) -> Result<Result<BackendAction, ReplBackendError>, CliError>
where
    B: ReplBackend,
{
    output
        .set_turn(turn.unwrap_or(fallback_turn))
        .map_err(|error| CliError::Io {
            message: error.to_string(),
        })?;
    let mut render_error = None;
    let mut emit = |event| {
        if render_error.is_some() {
            return;
        }
        if let Err(error) = output.render(&event) {
            render_error = Some(error);
        }
    };
    let action = backend.submit(input, &mut emit);
    if let Some(error) = render_error {
        return Err(CliError::Io {
            message: error.to_string(),
        });
    }
    Ok(action)
}
