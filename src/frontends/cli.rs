//! Binary CLI composition, provider selection, and event rendering.

use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal, Read as _, Write as _};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

use clap::builder::PossibleValuesParser;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

use crate::provider::codex::{ChatGptCodexConfig, ChatGptCodexModel, CodexAuthError};
use crate::provider::conversation::Conversation;
use crate::provider::model::{
    BearerToken, CancellationToken, ConversationModel, ModelConfigError, ModelError,
    ModelEventSink, ModelGeneration, ModelRequestMetadata, ModelRequestMode, ModelToolDefinition,
    OpenAiChatCompletionsConfig, OpenAiChatCompletionsModel, ReasoningEffort,
};
use crate::repl::{
    AnsiAgentBackend, BackendAction, DEFAULT_COMMAND_COLUMNS, HumanTurnPresenter, ModelStepBudget,
    OutputStyle, PresentationMode, ReplBackend, ReplBackendError, ReplEvent, ReplInput, ReplOutput,
    ReplSession, TerminalRepl, TurnCompletion, command_preview,
};
use crate::runtime::agent::{CodingAgent, CodingAgentError};
use crate::runtime::harness::{Harness, HarnessError, HarnessSession, SessionEnvironment};
use crate::surface::compiler::{
    BaselineSchemaCompiler, DynamicSchemaCompiler, SchemaConstraintMode, StaticSchemaCompiler,
};

#[derive(Debug, Parser)]
#[command(
    name = "ansi",
    version,
    about = "Interprets interactive or one-shot coding-agent sessions",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    session: CliSessionArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    Completions(CompletionArgs),
}

#[derive(Debug, Args)]
struct CliSessionArgs {
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,
    #[command(flatten)]
    model: ModelArgs,
    #[arg(
        long,
        value_name = "N",
        help = "Limit model/tool steps for one submission; unlimited when omitted"
    )]
    max_steps: Option<NonZeroUsize>,
    #[command(flatten)]
    persistence: PersistenceArgs,
    #[arg(long, help = "Emit newline-delimited structured events")]
    json: bool,
}

#[derive(Debug, Args)]
struct PersistenceArgs {
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "ephemeral",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    session_store: Option<PathBuf>,
    #[arg(
        long,
        value_name = "SESSION_ID",
        conflicts_with = "ephemeral",
        help = "Resume an existing session instead of starting a new one"
    )]
    session: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["session_store", "session"],
        help = "Disable session persistence for this invocation"
    )]
    ephemeral: bool,
}

#[derive(Debug, Args)]
struct CompletionArgs {
    #[arg(value_enum)]
    shell: Shell,
}

impl PersistenceArgs {
    fn resolve(self) -> Result<(Option<PathBuf>, Option<String>), CliError> {
        if self.ephemeral {
            return Ok((None, None));
        }
        let session = self.session;
        if let Some(path) = self.session_store {
            return Ok((Some(path), session));
        }
        let Some(home) = env::var_os("HOME") else {
            return Err(CliError::Usage {
                message: String::from("HOME is not set; pass --session-store PATH or --ephemeral"),
            });
        };
        let directory = PathBuf::from(home).join(".ansi");
        fs::create_dir_all(&directory).map_err(|error| CliError::Io {
            message: format!(
                "could not create default session directory {}: {error}",
                directory.display()
            ),
        })?;
        #[cfg(unix)]
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
            CliError::Io {
                message: format!(
                    "could not protect default session directory {}: {error}",
                    directory.display()
                ),
            }
        })?;
        Ok((Some(directory.join("sessions.sqlite")), session))
    }
}

#[derive(Debug, Args)]
struct ModelArgs {
    #[arg(
        long,
        value_enum,
        env = "ANSI_PROVIDER",
        help = "Model transport; defaults to codex unless OpenAI endpoint flags are supplied"
    )]
    provider: Option<ModelProvider>,
    #[arg(long, env = "ANSI_BASE_URL", help = "Provider API base URL")]
    base_url: Option<String>,
    #[arg(
        long,
        env = "ANSI_MODEL",
        help = "Model identifier; Codex defaults to gpt-5.6-sol"
    )]
    model: Option<String>,
    #[arg(long, value_enum)]
    reasoning_effort: Option<ReasoningEffort>,
    #[arg(long, value_enum, default_value = "baseline")]
    constraints: SchemaConstraintMode,
    #[arg(long, help = "Compiled profile identity; defaults to the ansi default")]
    profile: Option<String>,
    #[arg(
        long,
        help = "Environment variable containing an OpenAI-compatible token"
    )]
    bearer_token_env: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ModelProvider {
    Codex,
    #[value(name = "openai")]
    OpenAi,
}

#[derive(Clone)]
enum CliModelConfig {
    Codex(ChatGptCodexConfig),
    OpenAi(OpenAiChatCompletionsConfig),
}

enum CliModel {
    Codex(ChatGptCodexModel),
    OpenAi(OpenAiChatCompletionsModel),
}

impl ConversationModel for CliModel {
    fn request_metadata(&self, mode: ModelRequestMode) -> ModelRequestMetadata {
        match self {
            Self::Codex(model) => model.request_metadata(mode),
            Self::OpenAi(model) => model.request_metadata(mode),
        }
    }

    fn generate<'a>(
        &'a mut self,
        system_prompt: &'a str,
        conversation: &'a Conversation,
        tools: &'a [ModelToolDefinition],
        mode: ModelRequestMode,
        events: &'a mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        match self {
            Self::Codex(model) => model.generate(
                system_prompt,
                conversation,
                tools,
                mode,
                events,
                cancellation,
            ),
            Self::OpenAi(model) => model.generate(
                system_prompt,
                conversation,
                tools,
                mode,
                events,
                cancellation,
            ),
        }
    }
}

#[derive(Clone)]
struct AgentLaunch {
    config: CliModelConfig,
    constraints: SchemaConstraintMode,
    profile: Option<String>,
}

type CliAgent = CodingAgent<CliModel, SessionEnvironment>;

impl ModelArgs {
    fn resolve(self) -> Result<AgentLaunch, CliError> {
        let Self {
            provider,
            base_url,
            model,
            reasoning_effort,
            constraints,
            profile,
            bearer_token_env,
        } = self;
        let provider = provider.unwrap_or_else(|| {
            if base_url.is_some() || bearer_token_env.is_some() {
                ModelProvider::OpenAi
            } else {
                ModelProvider::Codex
            }
        });
        let config = match provider {
            ModelProvider::Codex => {
                if bearer_token_env.is_some() {
                    return Err(CliError::Usage {
                        message: String::from(
                            "--bearer-token-env is only valid with --provider openai",
                        ),
                    });
                }
                let mut config =
                    ChatGptCodexConfig::subscription(base_url.as_deref(), model.as_deref())?;
                if let Some(effort) = reasoning_effort {
                    config = config.with_reasoning_effort(effort);
                }
                CliModelConfig::Codex(config)
            }
            ModelProvider::OpenAi => {
                let Some(base_url) = base_url else {
                    return Err(CliError::Usage {
                        message: "--base-url or ANSI_BASE_URL is required for --provider openai"
                            .to_owned(),
                    });
                };
                let Some(model) = model else {
                    return Err(CliError::Usage {
                        message: "--model or ANSI_MODEL is required for --provider openai"
                            .to_owned(),
                    });
                };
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
                CliModelConfig::OpenAi(config)
            }
        };
        Ok(AgentLaunch {
            config,
            constraints,
            profile,
        })
    }
}

impl AgentLaunch {
    fn model_name(&self) -> &str {
        match &self.config {
            CliModelConfig::Codex(config) => config.model(),
            CliModelConfig::OpenAi(config) => config.model(),
        }
    }

    fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    fn model(&self) -> CliModel {
        match &self.config {
            CliModelConfig::Codex(config) => {
                CliModel::Codex(ChatGptCodexModel::new(config.clone()))
            }
            CliModelConfig::OpenAi(config) => {
                CliModel::OpenAi(OpenAiChatCompletionsModel::new(config.clone()))
            }
        }
    }

    fn configure_agent(&self, agent: CliAgent) -> CliAgent {
        match self.constraints {
            SchemaConstraintMode::Baseline => agent.with_compiler(BaselineSchemaCompiler::new()),
            SchemaConstraintMode::Static => agent.with_compiler(StaticSchemaCompiler::new()),
            SchemaConstraintMode::Dynamic => agent.with_compiler(DynamicSchemaCompiler::new()),
        }
    }

    fn interactive_agent(&self, session: HarnessSession) -> CliAgent {
        let agent = session.into_interactive_agent(self.model());
        self.configure_agent(agent)
    }
}

#[derive(Debug)]
enum CliError {
    CodexAuth(CodexAuthError),
    Configuration(ModelConfigError),
    CodingAgent(CodingAgentError),
    Harness(HarnessError),
    MissingBearerToken { name: String, message: String },
    Io { message: String },
    Usage { message: String },
}

enum ReplCliOutput {
    Human(HumanTurnPresenter<io::Stdout>),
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
            return Self::Human(HumanTurnPresenter::new(stdout, turn, style));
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

    fn begin_submission(&mut self, turn: u64, mode: PresentationMode) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.begin_submission(turn, mode),
            Self::Raw {
                assistant: _assistant,
            } => Ok(()),
            Self::Json => Ok(()),
        }
    }

    fn render(&mut self, output: &ReplOutput) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.render(output),
            Self::Raw { assistant } => {
                match output {
                    ReplOutput::AssistantText(text) => {
                        assistant.clear();
                        assistant.push_str(text);
                    }
                    ReplOutput::AssistantDelta(text) => assistant.push_str(text),
                    ReplOutput::ShellCommand(command) => {
                        assistant.clear();
                        let width = DEFAULT_COMMAND_COLUMNS.saturating_sub(2);
                        eprintln!("$ {}", command_preview(command, width));
                    }
                    ReplOutput::CommandOutput(output) => eprintln!("{output}"),
                    ReplOutput::CommandResult(result) => eprintln!("{}", result.rendered()),
                    ReplOutput::Activity(_activity) | ReplOutput::ActivityFinished(_activity) => {}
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
            Self::Human(presenter) => presenter.flush(),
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

    fn finish_turn(&mut self, completion: TurnCompletion) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.finish_turn(completion),
            Self::Raw {
                assistant: _assistant,
            } => Ok(()),
            Self::Json => io::stdout().flush(),
        }
    }
}

impl From<CodexAuthError> for CliError {
    fn from(error: CodexAuthError) -> Self {
        Self::CodexAuth(error)
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CodexAuth(error) => write!(formatter, "Codex authentication failed: {error}"),
            Self::Configuration(error) => write!(formatter, "model configuration failed: {error}"),
            Self::CodingAgent(error) => error.fmt(formatter),
            Self::Harness(error) => error.fmt(formatter),
            Self::MissingBearerToken { name, message } => {
                write!(
                    formatter,
                    "could not read bearer token from {name}: {message}"
                )
            }
            Self::Io { message } => write!(formatter, "terminal I/O failed: {message}"),
            Self::Usage { message } => formatter.write_str(message),
        }
    }
}

impl Error for CliError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CodexAuth(error) => Some(error),
            Self::Configuration(error) => Some(error),
            Self::CodingAgent(error) => Some(error),
            Self::Harness(error) => Some(error),
            Self::MissingBearerToken { .. } | Self::Io { .. } | Self::Usage { .. } => None,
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
    let command = Cli::command().mut_arg("profile", |argument| {
        configure_profile_argument(argument, &profile_names, default_profile.as_deref())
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

fn configure_profile_argument(
    argument: clap::Arg,
    profile_names: &[String],
    default_profile: Option<&str>,
) -> clap::Arg {
    let argument = argument
        .value_parser(PossibleValuesParser::new(profile_names.to_vec()))
        .required(default_profile.is_none());
    match default_profile {
        Some(default) => argument.help(format!("Compiled profile identity [default: {default}]")),
        None => argument.help("Compiled profile identity (required by this ansi build)"),
    }
}

fn execute(cli: Cli, harness: Harness) -> Result<u8, CliError> {
    match cli.command {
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
        None => run_session(cli.session, harness),
    }
}

fn run_session(args: CliSessionArgs, harness: Harness) -> Result<u8, CliError> {
    let CliSessionArgs {
        prompt,
        model,
        max_steps,
        persistence,
        json,
    } = args;
    let (session_store, selected_session) = persistence.resolve()?;
    let model = model.resolve()?;
    let session = harness.session(".", model.profile())?;
    let workspace_root = session.workspace_root().to_path_buf();
    let header = format!(
        "{} · {}",
        session.workspace_root().display(),
        model.model_name()
    );
    let agent = model.interactive_agent(session);
    let factory_model = model.clone();
    let step_budget = match max_steps {
        Some(limit) => ModelStepBudget::Limited(limit),
        None => ModelStepBudget::Unlimited,
    };
    let backend = AnsiAgentBackend::with_session_factory(agent, step_budget, move || {
        let session = harness
            .session(&workspace_root, factory_model.profile())
            .map_err(|error| error.to_string())?;
        Ok(factory_model.interactive_agent(session))
    });
    let mut backend = match session_store {
        Some(path) => match selected_session {
            Some(session) => backend.with_named_session_store(path, session),
            None => Ok(backend.with_fresh_session_store(path)),
        }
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
            Err(_error) => 1,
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
                    Err(_error) => {}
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
    let mode = presentation_mode(&input);
    output
        .begin_submission(turn.unwrap_or(fallback_turn), mode)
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
    if let Err(error) = &action {
        output
            .render(&ReplOutput::Error(error.to_string()))
            .map_err(|error| CliError::Io {
                message: error.to_string(),
            })?;
    }
    let completion = turn_completion(&action);
    output
        .finish_turn(completion)
        .map_err(|error| CliError::Io {
            message: error.to_string(),
        })?;
    Ok(action)
}

fn presentation_mode(input: &ReplInput) -> PresentationMode {
    match input {
        ReplInput::Text(_text) => PresentationMode::CompactAgentTurn,
        ReplInput::Shell(_command) => PresentationMode::Detailed,
        ReplInput::Magic(_command) => PresentationMode::Detailed,
    }
}

fn turn_completion(action: &Result<BackendAction, ReplBackendError>) -> TurnCompletion {
    let Err(error) = action else {
        return TurnCompletion::Succeeded;
    };
    if let ReplBackendError::Agent(CodingAgentError::Model(ModelError::Cancelled)) = error {
        return TurnCompletion::Cancelled;
    }
    TurnCompletion::Failed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_agent_text_uses_compact_presentation() {
        assert_eq!(
            presentation_mode(&ReplInput::Text(String::from("fix it"))),
            PresentationMode::CompactAgentTurn
        );
        assert_eq!(
            presentation_mode(&ReplInput::Shell(crate::repl::UserShellCommand::Captured(
                String::from("cargo test")
            ),)),
            PresentationMode::Detailed
        );
        assert_eq!(
            presentation_mode(&ReplInput::Magic(crate::repl::MagicCommand::Show(1))),
            PresentationMode::Detailed
        );
    }

    #[test]
    fn completion_distinguishes_success_failure_and_cancellation() {
        assert_eq!(
            turn_completion(&Ok(BackendAction::Continue)),
            TurnCompletion::Succeeded
        );
        assert_eq!(
            turn_completion(&Err(ReplBackendError::StepLimit { limit: 1 })),
            TurnCompletion::Failed
        );
        assert_eq!(
            turn_completion(&Err(ReplBackendError::Agent(CodingAgentError::Model(
                ModelError::Cancelled,
            )))),
            TurnCompletion::Cancelled
        );
    }
}
