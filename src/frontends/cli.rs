//! Binary CLI composition, provider selection, and event rendering.

use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal, Read as _, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

use chrono::Utc;
use clap::builder::PossibleValuesParser;
use clap::parser::ValueSource;
use clap::{ArgGroup, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use serde_json::{Value, json};

use crate::provider::codex::{ChatGptCodexConfig, ChatGptCodexModel, CodexAuthError};
use crate::provider::conversation::Conversation;
use crate::provider::model::{
    BearerToken, CancellationToken, ConversationModel, ModelConfigError, ModelError,
    ModelEventSink, ModelGeneration, ModelRequestMode, ModelToolDefinition,
    OpenAiChatCompletionsConfig, OpenAiChatCompletionsModel, ProviderRequest, ReasoningEffort,
};
use crate::repl::log::{ReplLogEntry, SessionInput};
use crate::repl::render::{format_command_status, render_request, session_command_observations};
use crate::repl::{
    ActivityKind, AnsiAgentBackend, BackendAction, CommandOutcome, DEFAULT_COMMAND_COLUMNS,
    HumanTurnPresenter, ModelStepBudget, OutputStyle, PresentationMode, ReplBackend,
    ReplBackendError, ReplEvent, ReplInput, ReplOutput, ReplSession, TerminalRepl, TurnCompletion,
    command_preview,
};
use crate::runtime::agent::{CodingAgent, CodingAgentError};
use crate::runtime::harness::{Harness, HarnessError, HarnessSession, SessionEnvironment};
use crate::runtime::session::SessionEvent;
use crate::runtime::trajectory::ModelInvocation;
use crate::skill::{
    SkillCatalogSnapshot, SkillDiagnostic, SkillDiagnosticSeverity, SkillDiscoveryPolicy,
    SkillError, SkillManifest, SkillScope, SkillSelector, discover_skills,
};
use crate::store::session::{
    SessionDeletion, SessionSnapshot, SessionSummary, delete_session, inspect_session,
    list_sessions, rebuild_store, rename_session, resolve_session, short_session_id,
    validate_session_name, verify_store,
};
use crate::surface::compiler::{
    BaselineSchemaCompiler, DynamicSchemaCompiler, SchemaConstraintMode, StaticSchemaCompiler,
};

#[derive(Debug, Parser)]
#[command(
    name = "ansi",
    version,
    about = "Interprets interactive or one-shot coding-agent sessions",
    subcommand_precedence_over_arg = true
)]
struct Cli {
    #[command(flatten)]
    shared: SharedArgs,
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    session: CliSessionArgs,
}

#[derive(Debug, Args)]
struct SharedArgs {
    #[arg(
        short = 'C',
        long,
        global = true,
        value_name = "PATH",
        help = "Select the workspace without changing the invoking shell directory"
    )]
    workspace: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    session_store: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Generates shell completion scripts.
    Completions(CompletionArgs),
    /// Lists and manages sessions for the current workspace.
    Sessions(SessionsArgs),
    /// Verifies or rebuilds the durable content store.
    Store(StoreArgs),
    /// Inspects and validates discovered Agent Skills packages.
    Skills(SkillsArgs),
}

#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
struct SkillsArgs {
    #[command(subcommand)]
    command: SkillsCommand,
}

#[derive(Debug, Subcommand)]
enum SkillsCommand {
    /// Lists the effective selected skill catalog and discovery diagnostics.
    List(SkillListArgs),
    /// Shows one selected skill's metadata, location, resources, and digest.
    Show(SkillShowArgs),
    /// Validates one skill directory or SKILL.md file in isolation.
    Validate(SkillValidateArgs),
}

#[derive(Debug, Args)]
struct SkillListArgs {
    #[command(flatten)]
    discovery: SkillDiscoveryArgs,
    #[arg(long, help = "Emit JSON instead of human-readable output")]
    json: bool,
}

#[derive(Clone, Copy)]
enum SkillValidation {
    Valid,
    Invalid,
}

#[derive(Debug, Args)]
struct SkillShowArgs {
    #[arg(value_name = "NAME", help = "Exact selected skill name")]
    name: String,
    #[command(flatten)]
    discovery: SkillDiscoveryArgs,
    #[arg(long, help = "Emit JSON instead of human-readable output")]
    json: bool,
}

#[derive(Debug, Args)]
struct SkillValidateArgs {
    #[arg(value_name = "PATH", help = "Skill directory or SKILL.md path")]
    path: PathBuf,
    #[arg(long, help = "Emit JSON instead of human-readable output")]
    json: bool,
}

#[derive(Debug, Args)]
struct StoreArgs {
    #[arg(
        long,
        global = true,
        help = "Emit JSON instead of human-readable output"
    )]
    json: bool,
    #[command(subcommand)]
    command: StoreCommand,
}

#[derive(Debug, Subcommand)]
enum StoreCommand {
    /// Verifies hashes, links, derivations, indexes, and session projections.
    Verify,
    /// Rebuilds disposable event indexes from canonical session graphs.
    Rebuild,
}

#[derive(Debug, Args)]
struct CliSessionArgs {
    #[arg(
        value_name = "PROMPT",
        help = "Prompt to run; omit for interactive mode"
    )]
    prompt: Option<String>,
    #[command(flatten)]
    model: ModelArgs,
    #[arg(
        long,
        value_name = "N",
        help = "Limit model/tool steps for one submission; unlimited when omitted"
    )]
    max_steps: Option<NonZeroUsize>,
    #[arg(
        long = "no-environment-discovery",
        action = clap::ArgAction::SetFalse,
        default_value_t = true,
        help = "Do not inspect platform details or catalogued CLI utilities"
    )]
    environment_discovery: bool,
    #[command(flatten)]
    discovery: SkillDiscoveryArgs,
    #[command(flatten)]
    persistence: PersistenceArgs,
    #[arg(
        long = "jsonl",
        alias = "json",
        help = "Emit versioned newline-delimited runtime events"
    )]
    jsonl: bool,
}

#[derive(Debug, Args)]
struct SkillDiscoveryArgs {
    #[arg(
        long,
        default_value = "all",
        value_name = "SELECTOR",
        help = "Select skills: all, none, project, global, or only:NAME[,NAME...]"
    )]
    skills: String,
    #[arg(
        long = "skill-dir",
        value_name = "PATH",
        help = "Add a higher-precedence skill discovery root"
    )]
    skill_dirs: Vec<PathBuf>,
}

impl SkillDiscoveryArgs {
    fn selector(&self) -> Result<SkillSelector, CliError> {
        SkillSelector::parse(&self.skills).map_err(skill_usage)
    }

    fn catalog(&self, workspace: &Path) -> Result<SkillCatalogSnapshot, CliError> {
        let selector = self.selector()?;
        let mut policy = SkillDiscoveryPolicy::default();
        for root in &self.skill_dirs {
            policy = policy.with_root(root.clone());
        }
        discover_skills(workspace, &policy, &selector).map_err(skill_usage)
    }
}

#[derive(Debug, Args)]
struct PersistenceArgs {
    #[arg(
        long,
        value_name = "SESSION",
        conflicts_with_all = ["ephemeral", "continue_session", "choose_session", "name"],
        help = "Resume by full ID, short ID, or name"
    )]
    resume: Option<String>,
    #[arg(
        long = "continue",
        conflicts_with_all = ["ephemeral", "resume", "choose_session", "name"],
        help = "Resume the most recently updated session in this workspace"
    )]
    continue_session: bool,
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["ephemeral", "resume", "continue_session", "choose_session"],
        help = "Give a new session a workspace-local name"
    )]
    name: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["ephemeral", "resume", "continue_session", "name"],
        help = "Choose a stored session interactively"
    )]
    choose_session: bool,
    #[arg(
        long,
        conflicts_with_all = ["session_store", "resume", "continue_session", "choose_session", "name"],
        help = "Disable session persistence for this invocation"
    )]
    ephemeral: bool,
}

#[derive(Debug, Args)]
struct CompletionArgs {
    #[arg(value_enum)]
    shell: Shell,
}

#[derive(Debug, Args)]
struct SessionsArgs {
    #[arg(long, global = true, help = "Emit one versioned JSON document")]
    json: bool,
    #[command(subcommand)]
    command: Option<SessionsCommand>,
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// Lists sessions in descending update order.
    List,
    /// Inspects one stored session without entering the REPL.
    Show(SessionShowArgs),
    /// Assigns a workspace-local name to a stored session.
    Rename(SessionRenameArgs),
    /// Removes a session namespace without deleting stored objects.
    Delete(SessionDeleteArgs),
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("turn_selector").args(["turn", "last"]).multiple(false)))]
struct SessionShowArgs {
    #[arg(value_name = "SESSION", help = "Session ID, short ID, or name")]
    session: String,
    #[arg(long, value_name = "TURN", conflicts_with = "events")]
    turn: Option<u64>,
    #[arg(long, conflicts_with = "events")]
    last: bool,
    #[arg(long, requires = "turn_selector", conflicts_with_all = ["events", "request"])]
    output: bool,
    #[arg(long, conflicts_with = "events")]
    request: bool,
    #[arg(long, conflicts_with_all = ["turn", "last", "output", "request"])]
    events: bool,
    #[arg(long, value_name = "EVENT", requires = "events")]
    after: Option<u64>,
    #[arg(long, value_name = "N", requires = "events")]
    limit: Option<NonZeroUsize>,
}

#[derive(Debug, Args)]
struct SessionRenameArgs {
    #[arg(value_name = "SESSION", help = "Session ID, short ID, or name")]
    session: String,
    #[arg(value_name = "NAME", help = "New workspace-local name")]
    name: String,
}

#[derive(Debug, Args)]
struct SessionDeleteArgs {
    #[arg(value_name = "SESSION", help = "Session ID, short ID, or name")]
    session: String,
    #[arg(long, help = "Skip interactive confirmation")]
    yes: bool,
}

enum SessionRequest {
    Fresh { name: Option<String> },
    Continue,
    Resume { query: String },
    Choose,
}

impl PersistenceArgs {
    fn resolve(self, path: Option<PathBuf>) -> Result<(Option<PathBuf>, SessionRequest), CliError> {
        if self.ephemeral {
            return Ok((None, SessionRequest::Fresh { name: None }));
        }
        let request = if self.continue_session {
            SessionRequest::Continue
        } else if self.choose_session {
            SessionRequest::Choose
        } else if let Some(query) = self.resume {
            SessionRequest::Resume { query }
        } else {
            SessionRequest::Fresh { name: self.name }
        };
        let path = session_store_path(path, DirectoryCreation::Create)?;
        Ok((Some(path), request))
    }
}

#[derive(Clone, Copy)]
enum DirectoryCreation {
    Create,
    Preserve,
}

fn session_store_path(
    path: Option<PathBuf>,
    creation: DirectoryCreation,
) -> Result<PathBuf, CliError> {
    if let Some(path) = path {
        return Ok(path);
    }
    let Some(home) = env::var_os("HOME") else {
        return Err(CliError::Usage {
            message: String::from("HOME is not set; pass --session-store PATH or --ephemeral"),
        });
    };
    let directory = PathBuf::from(home).join(".ansi");
    match creation {
        DirectoryCreation::Create => {
            fs::create_dir_all(&directory).map_err(|error| CliError::Io {
                message: format!(
                    "could not create default session directory {}: {error}",
                    directory.display()
                ),
            })?;
            #[cfg(unix)]
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).map_err(
                |error| CliError::Io {
                    message: format!(
                        "could not protect default session directory {}: {error}",
                        directory.display()
                    ),
                },
            )?;
        }
        DirectoryCreation::Preserve => {}
    }
    Ok(directory.join("sessions.sqlite"))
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
    #[arg(long, value_enum, help = "Schema constraint mode [default: baseline]")]
    constraints: Option<SchemaConstraintMode>,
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
    fn prepare_request(
        &self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
        mode: ModelRequestMode,
    ) -> Result<ProviderRequest, ModelError> {
        match self {
            Self::Codex(model) => model.prepare_request(system_prompt, conversation, tools, mode),
            Self::OpenAi(model) => model.prepare_request(system_prompt, conversation, tools, mode),
        }
    }

    fn generate<'a>(
        &'a mut self,
        request: &'a ProviderRequest,
        events: &'a mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        match self {
            Self::Codex(model) => model.generate(request, events, cancellation),
            Self::OpenAi(model) => model.generate(request, events, cancellation),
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
            constraints: constraints.unwrap_or(SchemaConstraintMode::Baseline),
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
    Session { message: String },
    Usage { message: String },
}

impl CliError {
    const fn exit_code(&self) -> u8 {
        match self {
            Self::Usage { message: _message } => 2,
            Self::CodexAuth(_error) => 1,
            Self::Configuration(_error) => 1,
            Self::CodingAgent(_error) => 1,
            Self::Harness(_error) => 1,
            Self::MissingBearerToken {
                name: _name,
                message: _message,
            } => 1,
            Self::Io { message: _message } => 1,
            Self::Session { message: _message } => 1,
        }
    }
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
                let output = serde_json::to_string(&json!({
                    "schema": "ansi.runtime_event.v1",
                    "event": runtime_output_value(output),
                }))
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
            Self::Session { message } => formatter.write_str(message),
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
            Self::MissingBearerToken { .. }
            | Self::Io { .. }
            | Self::Session { .. }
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
    let command = Cli::command().mut_arg("profile", |argument| {
        configure_profile_argument(argument, &profile_names, default_profile.as_deref())
    });
    let matches = command.get_matches();
    let explicit_run_options = has_explicit_run_options(&matches);
    let cli = Cli::from_arg_matches(&matches).expect("clap matches must decode into the CLI");
    let exit_code = match execute(cli, harness, explicit_run_options) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            error.exit_code()
        }
    };
    ExitCode::from(exit_code)
}

fn has_explicit_run_options(matches: &clap::ArgMatches) -> bool {
    let option_ids = [
        "provider",
        "base_url",
        "model",
        "reasoning_effort",
        "constraints",
        "profile",
        "bearer_token_env",
        "skills",
        "skill_dirs",
    ];
    for id in option_ids {
        if matches.value_source(id) == Some(ValueSource::CommandLine) {
            return true;
        }
    }
    false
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
        Some(default) => argument.help(format!("Agent behavior profile [default: {default}]")),
        None => argument.help("Agent behavior profile (required by this ansi build)"),
    }
}

fn execute(cli: Cli, harness: Harness, explicit_run_options: bool) -> Result<u8, CliError> {
    let Cli {
        shared,
        command,
        session,
    } = cli;
    match command {
        Some(Command::Completions(args)) => {
            reject_run_options(&session, explicit_run_options)?;
            if shared.workspace.is_some() || shared.session_store.is_some() {
                return Err(CliError::Usage {
                    message: "completions does not accept workspace or session-store selection"
                        .to_owned(),
                });
            }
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
        Some(Command::Sessions(args)) => {
            reject_run_options(&session, explicit_run_options)?;
            run_sessions(args, shared)
        }
        Some(Command::Skills(args)) => {
            reject_run_options(&session, explicit_run_options)?;
            if shared.session_store.is_some() {
                return Err(CliError::Usage {
                    message: "skills commands do not accept session-store selection".to_owned(),
                });
            }
            run_skills(args, shared.workspace)
        }
        Some(Command::Store(args)) => {
            reject_run_options(&session, explicit_run_options)?;
            if shared.workspace.is_some() {
                return Err(CliError::Usage {
                    message: "store commands do not accept workspace selection".to_owned(),
                });
            }
            run_store(args, shared.session_store)
        }
        None => run_session(session, harness, shared),
    }
}

fn reject_run_options(args: &CliSessionArgs, explicit_model_options: bool) -> Result<(), CliError> {
    let persistence = &args.persistence;
    let has_persistence_option = persistence.resume.is_some()
        || persistence.continue_session
        || persistence.name.is_some()
        || persistence.choose_session
        || persistence.ephemeral;
    if args.prompt.is_some()
        || explicit_model_options
        || !args.environment_discovery
        || has_persistence_option
        || args.max_steps.is_some()
        || args.jsonl
    {
        return Err(usage_error(
            "interpreter options cannot be used with an administrative command",
        ));
    }
    Ok(())
}

fn run_store(args: StoreArgs, session_store: Option<PathBuf>) -> Result<u8, CliError> {
    let path = session_store_path(session_store, DirectoryCreation::Preserve)?;
    match args.command {
        StoreCommand::Verify => {
            let report = verify_store(&path).map_err(session_backend_error)?;
            if args.json {
                println!(
                    "{}",
                    encode_cli_json(&json!({
                        "schema": "ansi.store_verification.v1",
                        "objects": report.objects,
                        "derivations": report.derivations,
                        "refs": report.refs,
                        "index_entries": report.index_entries,
                        "workspaces": report.workspaces,
                        "sessions": report.sessions,
                    }))?
                );
            } else {
                println!(
                    "verified {} objects, {} derivations, {} refs, and {} index entries across {} workspaces and {} sessions",
                    report.objects,
                    report.derivations,
                    report.refs,
                    report.index_entries,
                    report.workspaces,
                    report.sessions,
                );
            }
        }
        StoreCommand::Rebuild => {
            let report = rebuild_store(&path).map_err(session_backend_error)?;
            if args.json {
                println!(
                    "{}",
                    encode_cli_json(&json!({
                        "schema": "ansi.store_rebuild.v1",
                        "workspaces": report.workspaces,
                        "index_entries": report.index_entries,
                    }))?
                );
            } else {
                println!(
                    "rebuilt {} event indexes across {} workspaces",
                    report.index_entries, report.workspaces,
                );
            }
        }
    }
    Ok(0)
}

fn run_skills(args: SkillsArgs, workspace: Option<PathBuf>) -> Result<u8, CliError> {
    let SkillsArgs { command } = args;
    match command {
        SkillsCommand::List(list) => {
            let SkillListArgs { discovery, json } = list;
            let workspace = canonical_workspace(workspace.as_deref())?;
            let catalog = discovery.catalog(&workspace)?;
            render_skill_catalog(&catalog, json)?;
            Ok(0)
        }
        SkillsCommand::Show(show) => {
            let SkillShowArgs {
                name,
                discovery,
                json,
            } = show;
            let workspace = canonical_workspace(workspace.as_deref())?;
            let catalog = discovery.catalog(&workspace)?;
            render_skill(&catalog, &name, json)?;
            Ok(0)
        }
        SkillsCommand::Validate(validate) => {
            let SkillValidateArgs { path, json } = validate;
            validate_skill(path, json)
        }
    }
}

fn render_skill_catalog(catalog: &SkillCatalogSnapshot, json_output: bool) -> Result<(), CliError> {
    if json_output {
        println!("{}", encode_cli_json(catalog)?);
        return Ok(());
    }
    if catalog.effective.is_empty() {
        println!("no selected skills");
    }
    for manifest in &catalog.effective {
        println!(
            "${} [{}] {}\n  {}",
            manifest.name,
            skill_scope(manifest.scope),
            manifest.description,
            manifest.discovered_path.display()
        );
    }
    if !catalog.shadowed.is_empty() {
        println!("shadowed skills:");
        for shadowed in &catalog.shadowed {
            println!(
                "  {}: {} shadows {}",
                shadowed.name,
                shadowed.selected.display(),
                shadowed.shadowed.display()
            );
        }
    }
    render_skill_diagnostics(&catalog.diagnostics);
    Ok(())
}

fn render_skill(
    catalog: &SkillCatalogSnapshot,
    name: &str,
    json_output: bool,
) -> Result<(), CliError> {
    let Some(manifest) = catalog.get(name) else {
        return Err(CliError::Usage {
            message: format!(
                "skill {name} is not selected; selected skills are {}",
                selected_skill_names(catalog)
            ),
        });
    };
    if json_output {
        println!(
            "{}",
            encode_cli_json(&json!({
                "skill": manifest,
                "diagnostics": catalog.diagnostics,
            }))?
        );
        return Ok(());
    }
    println!("name: {}", manifest.name);
    println!("description: {}", manifest.description);
    println!("scope: {}", skill_scope(manifest.scope));
    println!("path: {}", manifest.discovered_path.display());
    println!("digest: {}", manifest.digest.as_str());
    if let Some(license) = &manifest.license {
        println!("license: {license}");
    }
    if let Some(compatibility) = &manifest.compatibility {
        println!("compatibility: {compatibility}");
    }
    if let Some(allowed_tools) = &manifest.allowed_tools {
        println!("allowed-tools: {}", encode_cli_json(allowed_tools)?);
    }
    if !manifest.metadata.is_empty() {
        println!("metadata: {}", encode_cli_json(&manifest.metadata)?);
    }
    println!("resources:");
    if manifest.resources.is_empty() {
        println!("  (none)");
    }
    for resource in &manifest.resources {
        println!("  {}", resource.display());
    }
    render_skill_diagnostics(&catalog.diagnostics);
    Ok(())
}

fn validate_skill(path: PathBuf, json_output: bool) -> Result<u8, CliError> {
    let path = fs::canonicalize(&path).map_err(|error| CliError::Usage {
        message: format!(
            "could not resolve skill package {}: {error}",
            path.display()
        ),
    })?;
    let metadata = fs::metadata(&path).map_err(|error| CliError::Io {
        message: error.to_string(),
    })?;
    let path = if metadata.is_dir() {
        path.join("SKILL.md")
    } else {
        if path.file_name().and_then(|name| name.to_str()) != Some("SKILL.md") {
            return Err(CliError::Usage {
                message: "skill manifest file must be named SKILL.md".to_owned(),
            });
        }
        path
    };
    if !path.is_file() {
        return Err(CliError::Usage {
            message: format!("skill package does not contain {}", path.display()),
        });
    }
    let Some(root) = path.parent() else {
        return Err(CliError::Usage {
            message: "skill manifest has no package directory".to_owned(),
        });
    };
    let policy = SkillDiscoveryPolicy::explicit(vec![root.to_path_buf()]);
    let catalog = discover_skills(root, &policy, &SkillSelector::All).map_err(skill_usage)?;
    let mut manifest = None;
    for candidate in &catalog.effective {
        if candidate.discovered_path == path {
            manifest = Some(candidate);
            break;
        }
    }
    let mut validation = match manifest {
        Some(_manifest) => SkillValidation::Valid,
        None => SkillValidation::Invalid,
    };
    for diagnostic in &catalog.diagnostics {
        match diagnostic.severity {
            SkillDiagnosticSeverity::Warning => {}
            SkillDiagnosticSeverity::Error => validation = SkillValidation::Invalid,
        }
    }
    let valid = match validation {
        SkillValidation::Valid => true,
        SkillValidation::Invalid => false,
    };
    if json_output {
        println!(
            "{}",
            encode_cli_json(&json!({
                "valid": valid,
                "skill": manifest,
                "diagnostics": catalog.diagnostics,
            }))?
        );
    } else {
        match (manifest, validation) {
            (Some(manifest), SkillValidation::Valid) => println!(
                "valid skill {} ({})",
                manifest.name,
                manifest.digest.as_str()
            ),
            (Some(_manifest), SkillValidation::Invalid) => {
                println!("invalid skill {}", path.display())
            }
            (None, SkillValidation::Valid) => {
                println!("invalid skill {}", path.display())
            }
            (None, SkillValidation::Invalid) => {
                println!("invalid skill {}", path.display())
            }
        }
        render_skill_diagnostics(&catalog.diagnostics);
    }
    match validation {
        SkillValidation::Valid => Ok(0),
        SkillValidation::Invalid => Ok(1),
    }
}

fn render_skill_diagnostics(diagnostics: &[SkillDiagnostic]) {
    if diagnostics.is_empty() {
        return;
    }
    println!("diagnostics:");
    for diagnostic in diagnostics {
        let severity = match diagnostic.severity {
            SkillDiagnosticSeverity::Warning => "warning",
            SkillDiagnosticSeverity::Error => "error",
        };
        match &diagnostic.path {
            Some(path) => println!(
                "  {severity} [{}] {} ({})",
                diagnostic.code,
                diagnostic.message,
                path.display()
            ),
            None => println!("  {severity} [{}] {}", diagnostic.code, diagnostic.message),
        }
    }
}

fn skill_scope(scope: SkillScope) -> &'static str {
    match scope {
        SkillScope::Explicit => "explicit",
        SkillScope::Project => "project",
        SkillScope::Global => "global",
    }
}

fn selected_skill_names(catalog: &SkillCatalogSnapshot) -> String {
    let mut names = String::new();
    for SkillManifest { name, .. } in &catalog.effective {
        if !names.is_empty() {
            names.push_str(", ");
        }
        names.push_str(name);
    }
    if names.is_empty() {
        "(none)".to_owned()
    } else {
        names
    }
}

fn skill_usage(error: SkillError) -> CliError {
    CliError::Usage {
        message: error.to_string(),
    }
}

enum ResolvedSessionRequest {
    Fresh { name: Option<String> },
    Resume { id: String },
}

fn run_sessions(args: SessionsArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let path = session_store_path(shared.session_store, DirectoryCreation::Preserve)?;
    let workspace_root = canonical_workspace(shared.workspace.as_deref())?;
    let summaries = list_sessions(&path, &workspace_root).map_err(session_backend_error)?;
    match args.command {
        Some(SessionsCommand::List) | None => {
            render_session_catalog(&workspace_root, &summaries, args.json)?;
        }
        Some(SessionsCommand::Show(show)) => {
            let session = resolve_session_query(&summaries, &show.session)?;
            let snapshot = inspect_session(&path, &workspace_root, &session.id)
                .map_err(session_backend_error)?;
            render_session_inspection(&workspace_root, &snapshot, &show, args.json)?;
        }
        Some(SessionsCommand::Rename(rename)) => {
            let session = resolve_session_query(&summaries, &rename.session)?;
            let old_name = session.name.clone();
            rename_session(&path, &workspace_root, &session.id, &rename.name)
                .map_err(session_backend_error)?;
            if args.json {
                println!(
                    "{}",
                    encode_cli_json(&json!({
                        "schema": "ansi.session_rename.v1",
                        "id": session.id,
                        "old_name": old_name,
                        "name": rename.name,
                    }))?
                );
            } else {
                println!(
                    "renamed {} to {}",
                    short_session_id(&session.id),
                    rename.name
                );
            }
        }
        Some(SessionsCommand::Delete(delete)) => {
            let session = resolve_session_query(&summaries, &delete.session)?;
            if !delete.yes {
                if args.json || !io::stdin().is_terminal() {
                    return Err(CliError::Usage {
                        message:
                            "sessions delete requires --yes when confirmation cannot be requested"
                                .to_owned(),
                    });
                }
                if !confirm_session_deletion(session)? {
                    return Ok(1);
                }
            }
            let deletion = delete_session(&path, &workspace_root, &session.id)
                .map_err(session_backend_error)?;
            render_session_deletion(&deletion, args.json)?;
        }
    }
    Ok(0)
}

fn resolve_session_request(
    path: Option<&std::path::Path>,
    workspace_root: &std::path::Path,
    request: SessionRequest,
) -> Result<ResolvedSessionRequest, CliError> {
    match request {
        SessionRequest::Fresh { name } => {
            if let Some(name) = &name {
                validate_new_session_name(path, workspace_root, name)?;
            }
            Ok(ResolvedSessionRequest::Fresh { name })
        }
        SessionRequest::Continue => {
            let summaries = load_requested_sessions(path, workspace_root)?;
            let Some(summary) = summaries.first() else {
                return Err(CliError::Usage {
                    message: "no stored sessions exist in this workspace".to_owned(),
                });
            };
            Ok(ResolvedSessionRequest::Resume {
                id: summary.id.clone(),
            })
        }
        SessionRequest::Resume { query } => {
            let summaries = load_requested_sessions(path, workspace_root)?;
            let summary = resolve_session_query(&summaries, &query)?;
            Ok(ResolvedSessionRequest::Resume {
                id: summary.id.clone(),
            })
        }
        SessionRequest::Choose => {
            let summaries = load_requested_sessions(path, workspace_root)?;
            let summary = choose_session(&summaries)?;
            Ok(ResolvedSessionRequest::Resume { id: summary.id })
        }
    }
}

fn validate_new_session_name(
    path: Option<&std::path::Path>,
    workspace_root: &std::path::Path,
    name: &str,
) -> Result<(), CliError> {
    validate_session_name(name).map_err(session_backend_error)?;
    let Some(path) = path else {
        return Err(CliError::Usage {
            message: "named sessions require persistence".to_owned(),
        });
    };
    let summaries = list_sessions(path, workspace_root).map_err(session_backend_error)?;
    ensure_available_session_name(&summaries, name)
}

fn load_requested_sessions(
    path: Option<&std::path::Path>,
    workspace_root: &std::path::Path,
) -> Result<Vec<SessionSummary>, CliError> {
    let Some(path) = path else {
        return Err(CliError::Usage {
            message: "resuming requires session persistence".to_owned(),
        });
    };
    let summaries = list_sessions(path, workspace_root).map_err(session_backend_error)?;
    if summaries.is_empty() {
        return Err(CliError::Usage {
            message: "no stored sessions exist in this workspace".to_owned(),
        });
    }
    Ok(summaries)
}

fn resolve_session_query<'a>(
    summaries: &'a [SessionSummary],
    query: &str,
) -> Result<&'a SessionSummary, CliError> {
    resolve_session(summaries, query).map_err(|error| CliError::Usage {
        message: error.to_string(),
    })
}

fn ensure_available_session_name(summaries: &[SessionSummary], name: &str) -> Result<(), CliError> {
    for summary in summaries {
        let Some(existing) = &summary.name else {
            continue;
        };
        if existing.eq_ignore_ascii_case(name) {
            return Err(CliError::Usage {
                message: format!("session name {name} is already used by {}", summary.id),
            });
        }
    }
    Ok(())
}

fn choose_session(summaries: &[SessionSummary]) -> Result<SessionSummary, CliError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(CliError::Usage {
            message: "--resume without a value requires a terminal; pass an ID or name".to_owned(),
        });
    }
    println!("Select a session:\n");
    for (index, summary) in summaries.iter().enumerate() {
        println!(
            "  {}) {}",
            index.saturating_add(1),
            format_session_summary(summary)
        );
    }
    print!("\nSession [1]: ");
    io::stdout().flush().map_err(|error| CliError::Io {
        message: error.to_string(),
    })?;
    let mut selection = String::new();
    io::stdin()
        .read_line(&mut selection)
        .map_err(|error| CliError::Io {
            message: error.to_string(),
        })?;
    let selection = selection.trim();
    if selection.is_empty() {
        let Some(summary) = summaries.first() else {
            return Err(CliError::Usage {
                message: "no stored sessions exist in this workspace".to_owned(),
            });
        };
        return Ok(summary.clone());
    }
    match selection.parse::<usize>() {
        Ok(index) => {
            let index = index.checked_sub(1);
            let Some(index) = index else {
                return Err(CliError::Usage {
                    message: format!("invalid session selection {selection}"),
                });
            };
            let Some(summary) = summaries.get(index) else {
                return Err(CliError::Usage {
                    message: format!("invalid session selection {selection}"),
                });
            };
            return Ok(summary.clone());
        }
        Err(_error) => {}
    }
    resolve_session_query(summaries, selection).cloned()
}

fn render_session_catalog(
    workspace_root: &std::path::Path,
    summaries: &[SessionSummary],
    json_output: bool,
) -> Result<(), CliError> {
    if json_output {
        let mut values = Vec::new();
        for summary in summaries {
            values.push(json!({
                "id": summary.id,
                "name": summary.name,
                "preview": summary.preview,
                "updated_at_millis": summary.updated_at_millis,
                "last_event": summary.last_event,
                "snapshot_state": snapshot_state(summary.checkpoint_count),
                "checkpoint_count": summary.checkpoint_count,
            }));
        }
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": "ansi.session_catalog.v1",
                "workspace_root": workspace_root,
                "sessions": values,
            }))?
        );
        return Ok(());
    }
    if summaries.is_empty() {
        println!("No sessions in this workspace.");
        return Ok(());
    }
    for summary in summaries {
        println!("{}", format_session_summary(summary));
    }
    Ok(())
}

fn format_session_summary(summary: &SessionSummary) -> String {
    let id = short_session_id(&summary.id);
    let age = format_session_age(summary.updated_at_millis);
    let mut description = match &summary.name {
        Some(name) => name.clone(),
        None => summary
            .preview
            .clone()
            .unwrap_or_else(|| "(untitled)".to_owned()),
    };
    match (&summary.name, &summary.preview) {
        (Some(_name), Some(preview)) if preview != &description => {
            description.push_str(" — ");
            description.push_str(preview);
        }
        (Some(_), Some(_)) | (Some(_), None) | (None, Some(_)) | (None, None) => {}
    }
    format!("{id:<8} {age:<12} {description}")
}

fn format_session_age(updated_at_millis: Option<i64>) -> String {
    let Some(updated_at_millis) = updated_at_millis else {
        return "unknown".to_owned();
    };
    let elapsed = Utc::now()
        .timestamp_millis()
        .saturating_sub(updated_at_millis)
        / 1_000;
    if elapsed < 60 {
        return "now".to_owned();
    }
    if elapsed < 3_600 {
        return format!("{}m ago", elapsed / 60);
    }
    if elapsed < 86_400 {
        return format!("{}h ago", elapsed / 3_600);
    }
    format!("{}d ago", elapsed / 86_400)
}

fn canonical_workspace(path: Option<&std::path::Path>) -> Result<PathBuf, CliError> {
    let path = path.unwrap_or_else(|| std::path::Path::new("."));
    fs::canonicalize(path).map_err(|error| CliError::Io {
        message: format!("could not resolve workspace {}: {error}", path.display()),
    })
}

const fn snapshot_state(checkpoint_count: usize) -> &'static str {
    if checkpoint_count == 0 {
        "settled"
    } else {
        "unsettled"
    }
}

fn confirm_session_deletion(session: &SessionSummary) -> Result<bool, CliError> {
    let name = session.name.as_deref().unwrap_or("(unnamed)");
    let last_event = match session.last_event {
        Some(event) => event.to_string(),
        None => "none".to_owned(),
    };
    println!(
        "delete session {name} ({}, last event {last_event})\n\
         This removes only its namespace; content-addressed objects are retained.",
        short_session_id(&session.id),
    );
    print!("Continue? [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    let answer = answer.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

fn render_session_deletion(deletion: &SessionDeletion, json_output: bool) -> Result<(), CliError> {
    if json_output {
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": "ansi.session_deletion.v1",
                "id": deletion.id,
                "name": deletion.name,
                "last_event": deletion.last_event,
                "objects_deleted": 0,
            }))?
        );
    } else {
        println!(
            "deleted session namespace {} (0 objects deleted)",
            short_session_id(&deletion.id)
        );
    }
    Ok(())
}

fn render_session_inspection(
    workspace_root: &std::path::Path,
    snapshot: &SessionSnapshot,
    args: &SessionShowArgs,
    json_output: bool,
) -> Result<(), CliError> {
    let view = inspection_view(snapshot, args)?;
    if json_output {
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": "ansi.session_inspection.v1",
                "session": inspection_session_value(workspace_root, &snapshot.summary),
                "view": view,
            }))?
        );
        return Ok(());
    }
    render_inspection_human(snapshot, args)
}

fn inspection_session_value(workspace_root: &std::path::Path, summary: &SessionSummary) -> Value {
    json!({
        "id": summary.id,
        "name": summary.name,
        "workspace_root": workspace_root,
        "preview": summary.preview,
        "created_at_millis": summary.created_at_millis,
        "updated_at_millis": summary.updated_at_millis,
        "head_event": summary.last_event,
        "snapshot_state": snapshot_state(summary.checkpoint_count),
        "checkpoint_count": summary.checkpoint_count,
    })
}

fn inspection_view(snapshot: &SessionSnapshot, args: &SessionShowArgs) -> Result<Value, CliError> {
    if args.events {
        return Ok(events_view(snapshot, args.after, args.limit));
    }
    let selected = selected_turn(snapshot, args)?;
    if args.output {
        let Some(entry) = selected else {
            return Err(usage_error("--output requires a selected turn"));
        };
        let mut commands = Vec::new();
        for command in session_command_observations(entry) {
            commands.push(command_value(command));
        }
        return Ok(json!({
            "kind": "command_output",
            "turn": entry.turn,
            "event": entry.id.0,
            "commands": commands,
        }));
    }
    if args.request {
        let invocation = selected_invocation(snapshot, selected)?;
        return Ok(json!({
            "kind": "request",
            "invocation": invocation_value(invocation),
        }));
    }
    if let Some(entry) = selected {
        return Ok(json!({
            "kind": "turn",
            "turn": turn_value(entry, true),
        }));
    }
    let mut turns = Vec::new();
    for entry in snapshot.log.active_events() {
        if entry.turn.is_some() {
            turns.push(turn_value(entry, false));
        }
    }
    Ok(json!({"kind": "history", "turns": turns}))
}

fn selected_turn<'a>(
    snapshot: &'a SessionSnapshot,
    args: &SessionShowArgs,
) -> Result<Option<&'a ReplLogEntry>, CliError> {
    if let Some(turn) = args.turn {
        for entry in snapshot.log.active_events() {
            if entry.turn == Some(turn) {
                return Ok(Some(entry));
            }
        }
        return Err(usage_error(format!("turn {turn} does not exist")));
    }
    if args.last {
        let events = snapshot.log.active_events();
        for entry in events.into_iter().rev() {
            if entry.turn.is_some() {
                return Ok(Some(entry));
            }
        }
        return Err(usage_error("session has no numbered turns"));
    }
    Ok(None)
}

fn selected_invocation<'a>(
    snapshot: &'a SessionSnapshot,
    selected: Option<&'a ReplLogEntry>,
) -> Result<&'a ModelInvocation, CliError> {
    if let Some(entry) = selected {
        for event in entry.agent_events.iter().rev() {
            if let SessionEvent::ModelInvocationPrepared(invocation) = event {
                return Ok(invocation);
            }
        }
        let turn = entry.turn.unwrap_or_default();
        return Err(usage_error(format!("turn {turn} has no model request")));
    }
    let events = snapshot.log.active_events();
    for entry in events.into_iter().rev() {
        for event in entry.agent_events.iter().rev() {
            if let SessionEvent::ModelInvocationPrepared(invocation) = event {
                return Ok(invocation);
            }
        }
    }
    Err(usage_error("session has no committed model request"))
}

fn turn_value(entry: &ReplLogEntry, complete: bool) -> Value {
    let mut value = json!({
        "turn": entry.turn,
        "event": entry.id.0,
        "parent_event": event_number(entry.parent),
        "input": session_input_value(&entry.input),
    });
    if complete {
        let mut outputs = Vec::new();
        for output in &entry.output {
            outputs.push(runtime_output_value(output));
        }
        let mut journal = Vec::new();
        for event in &entry.agent_events {
            journal.push(session_event_value(event));
        }
        value["outputs"] = Value::Array(outputs);
        value["journal"] = Value::Array(journal);
    }
    value
}

fn session_input_value(input: &SessionInput) -> Value {
    match input {
        SessionInput::Text(text) => json!({"kind": "text", "text": text}),
        SessionInput::Shell(command) => json!({"kind": "shell", "command": command}),
        SessionInput::Diff => json!({"kind": "diff"}),
        SessionInput::Recovery => json!({"kind": "recovery"}),
    }
}

fn runtime_output_value(output: &ReplOutput) -> Value {
    match output {
        ReplOutput::AssistantText(text) => json!({"kind": "assistant_text", "text": text}),
        ReplOutput::AssistantDelta(text) => json!({"kind": "assistant_delta", "text": text}),
        ReplOutput::ShellCommand(command) => json!({"kind": "shell_command", "command": command}),
        ReplOutput::CommandOutput(output) => json!({"kind": "command_output", "output": output}),
        ReplOutput::CommandResult(result) => json!({
            "kind": "command_result",
            "outcome": command_outcome_name(result.outcome),
            "exit_code": result.exit_code,
            "duration_millis": result.duration_millis,
            "captured_lines": result.captured_lines,
            "capture_truncated": result.capture_truncated,
            "excerpt": result.excerpt,
        }),
        ReplOutput::Activity(activity) => activity_value("activity", activity),
        ReplOutput::ActivityFinished(activity) => activity_value("activity_finished", activity),
        ReplOutput::FileEdited(path) => json!({"kind": "file_edited", "path": path}),
        ReplOutput::Status(status) => json!({"kind": "status", "message": status}),
        ReplOutput::Notice(notice) => json!({"kind": "notice", "message": notice}),
        ReplOutput::Error(error) => json!({"kind": "error", "message": error}),
    }
}

fn activity_value(kind: &str, activity: &crate::repl::ReplActivity) -> Value {
    let (activity_kind, attempt) = match activity.kind {
        ActivityKind::Thinking { attempt } => ("thinking", Some(attempt)),
        ActivityKind::Running => ("running", None),
    };
    json!({
        "kind": kind,
        "activity": activity_kind,
        "attempt": attempt,
        "elapsed_millis": activity.elapsed_millis,
    })
}

const fn command_outcome_name(outcome: CommandOutcome) -> &'static str {
    match outcome {
        CommandOutcome::Succeeded => "succeeded",
        CommandOutcome::Failed => "failed",
        CommandOutcome::TimedOut => "timed_out",
        CommandOutcome::Signalled => "signalled",
    }
}

fn command_value(command: &crate::semantic::observation::CommandFinished) -> Value {
    json!({
        "command": command.command,
        "outcome": command_outcome_name(crate::repl::render::compact_command_result(command).outcome),
        "exit_code": command.exit_code,
        "stdout": command.stdout,
        "stdout_truncated": command.stdout_truncated,
        "stderr": command.stderr,
        "stderr_truncated": command.stderr_truncated,
        "duration_millis": command.duration_millis,
        "timed_out": command.timed_out,
    })
}

fn invocation_value(invocation: &ModelInvocation) -> Value {
    let request = &invocation.request;
    json!({
        "id": invocation.id().as_str(),
        "turn": invocation.turn,
        "attempt": invocation.attempt,
        "schema_mode": invocation.schema_mode,
        "workspace_revision": invocation.workspace_revision,
        "action_domain": invocation.action_domain,
        "skill_catalog_digest": invocation.skill_catalog_digest,
        "active_skill_digests": invocation.active_skill_digests,
        "request": {
            "provider": request.metadata().provider(),
            "model": request.metadata().model(),
            "options": request.metadata().options(),
            "mode": request.mode(),
            "system_prompt": request.system_prompt(),
            "conversation": request.conversation(),
            "tools": request.tools(),
            "payload": request.payload(),
            "payload_hash": request.payload_hash(),
        },
    })
}

fn session_event_value(event: &SessionEvent) -> Value {
    match event {
        SessionEvent::ModelInvocationPrepared(invocation) => {
            json!({"kind": "model_invocation_prepared", "invocation": invocation_value(invocation)})
        }
        SessionEvent::ModelInvocationFailed(failure) => {
            json!({"kind": "model_invocation_failed", "failure": failure})
        }
        SessionEvent::EffectRecorded(effect) => {
            json!({"kind": "effect_recorded", "effect": effect})
        }
        SessionEvent::ContextTransformed(transform) => {
            json!({"kind": "context_transformed", "transform": transform})
        }
        SessionEvent::MessageAppended(message) => {
            json!({"kind": "message_appended", "message": message})
        }
        SessionEvent::KnowledgeObserved(observation) => {
            json!({"kind": "knowledge_observed", "observation": observation})
        }
        SessionEvent::TraceAppended(trace) => json!({"kind": "trace_appended", "trace": trace}),
        SessionEvent::TurnRecorded(turn) => json!({"kind": "turn_recorded", "turn": turn}),
        SessionEvent::UserActionRecorded(action) => {
            json!({"kind": "user_action_recorded", "action": action})
        }
        SessionEvent::TurnStarted(turn) => json!({"kind": "turn_started", "turn": turn}),
        SessionEvent::StateChanged(state) => json!({"kind": "state_changed", "state": state}),
        SessionEvent::SkillCatalogObserved(catalog) => {
            json!({"kind": "skill_catalog_observed", "catalog": catalog})
        }
        SessionEvent::SkillActivated(activation) => {
            json!({"kind": "skill_activated", "activation": activation})
        }
        SessionEvent::SkillResourceRead(resource) => {
            json!({"kind": "skill_resource_read", "resource": resource})
        }
    }
}

fn events_view(
    snapshot: &SessionSnapshot,
    after: Option<u64>,
    limit: Option<NonZeroUsize>,
) -> Value {
    let after = after.unwrap_or_default();
    let mut events = Vec::new();
    for entry in snapshot.log.active_events() {
        if entry.id.0 <= after {
            continue;
        }
        if let Some(limit) = limit
            && events.len() == limit.get()
        {
            break;
        }
        let mut outputs = Vec::new();
        for output in &entry.output {
            outputs.push(runtime_output_value(output));
        }
        let mut journal = Vec::new();
        for event in &entry.agent_events {
            journal.push(session_event_value(event));
        }
        events.push(json!({
            "event": entry.id.0,
            "parent_event": event_number(entry.parent),
            "turn": entry.turn,
            "input": session_input_value(&entry.input),
            "outputs": outputs,
            "journal": journal,
        }));
    }
    let next_after = events
        .last()
        .and_then(|event| event.get("event"))
        .and_then(Value::as_u64)
        .unwrap_or(after);
    let mut checkpoints = Vec::new();
    for checkpoint in &snapshot.checkpoints {
        checkpoints.push(session_event_value(checkpoint));
    }
    json!({
        "kind": "events",
        "events": events,
        "checkpoints": checkpoints,
        "next_after": next_after,
    })
}

fn event_number(event: Option<crate::repl::log::SessionEventId>) -> Option<u64> {
    event.map(|event| event.0)
}

fn render_inspection_human(
    snapshot: &SessionSnapshot,
    args: &SessionShowArgs,
) -> Result<(), CliError> {
    if args.events {
        return render_events_human(snapshot, args.after, args.limit);
    }
    let selected = selected_turn(snapshot, args)?;
    if args.output {
        let Some(entry) = selected else {
            return Err(usage_error("--output requires a selected turn"));
        };
        return render_commands_human(entry);
    }
    if args.request {
        let invocation = selected_invocation(snapshot, selected)?;
        let rendered = render_request(invocation).map_err(session_backend_error)?;
        println!("{rendered}");
        return Ok(());
    }
    if let Some(entry) = selected {
        println!(
            "{} │ {}",
            entry.turn.unwrap_or_default(),
            entry.input.display()
        );
        for output in &entry.output {
            render_recorded_output(output);
        }
        return Ok(());
    }
    let summary = &snapshot.summary;
    let name = summary.name.as_deref().unwrap_or("(unnamed)");
    println!("session  {}  {name}", summary.id);
    println!("updated  {}", format_session_age(summary.updated_at_millis));
    println!("state    {}", snapshot_state(summary.checkpoint_count));
    match summary.last_event {
        Some(event) => println!("head     event {event}"),
        None => println!("head     none"),
    }
    println!();
    let mut found = false;
    for entry in snapshot.log.active_events() {
        let Some(turn) = entry.turn else {
            continue;
        };
        found = true;
        println!("{turn}  {}", entry.input.display());
    }
    if !found {
        println!("no submitted turns");
    }
    Ok(())
}

fn render_events_human(
    snapshot: &SessionSnapshot,
    after: Option<u64>,
    limit: Option<NonZeroUsize>,
) -> Result<(), CliError> {
    let after = after.unwrap_or_default();
    let mut count = 0_usize;
    for entry in snapshot.log.active_events() {
        if entry.id.0 <= after {
            continue;
        }
        if let Some(limit) = limit
            && count == limit.get()
        {
            break;
        }
        match entry.turn {
            Some(turn) => println!(
                "event {}  turn {turn}  {}",
                entry.id.0,
                entry.input.display()
            ),
            None => println!("event {}  {}", entry.id.0, entry.input.display()),
        }
        count = count.saturating_add(1);
    }
    for checkpoint in &snapshot.checkpoints {
        println!("checkpoint  {}", session_event_kind(checkpoint));
    }
    Ok(())
}

const fn session_event_kind(event: &SessionEvent) -> &'static str {
    match event {
        SessionEvent::ModelInvocationPrepared(_invocation) => "model_invocation_prepared",
        SessionEvent::ModelInvocationFailed(_failure) => "model_invocation_failed",
        SessionEvent::EffectRecorded(_effect) => "effect_recorded",
        SessionEvent::ContextTransformed(_transform) => "context_transformed",
        SessionEvent::MessageAppended(_message) => "message_appended",
        SessionEvent::KnowledgeObserved(_observation) => "knowledge_observed",
        SessionEvent::TraceAppended(_trace) => "trace_appended",
        SessionEvent::TurnRecorded(_turn) => "turn_recorded",
        SessionEvent::UserActionRecorded(_action) => "user_action_recorded",
        SessionEvent::TurnStarted(_turn) => "turn_started",
        SessionEvent::StateChanged(_state) => "state_changed",
        SessionEvent::SkillCatalogObserved(_catalog) => "skill_catalog_observed",
        SessionEvent::SkillActivated(_activation) => "skill_activated",
        SessionEvent::SkillResourceRead(_resource) => "skill_resource_read",
    }
}

fn render_recorded_output(output: &ReplOutput) {
    match output {
        ReplOutput::AssistantText(text)
        | ReplOutput::AssistantDelta(text)
        | ReplOutput::CommandOutput(text)
        | ReplOutput::Status(text)
        | ReplOutput::Notice(text) => println!("{text}"),
        ReplOutput::ShellCommand(command) => println!("$ {command}"),
        ReplOutput::CommandResult(result) => println!("{}", result.rendered()),
        ReplOutput::FileEdited(path) => println!("> edited {}", path.display()),
        ReplOutput::Error(error) => println!("error: {error}"),
        ReplOutput::Activity(_activity) | ReplOutput::ActivityFinished(_activity) => {}
    }
}

fn render_commands_human(entry: &ReplLogEntry) -> Result<(), CliError> {
    let commands = session_command_observations(entry);
    if commands.is_empty() {
        println!(
            "turn {} has no captured command output",
            entry.turn.unwrap_or_default()
        );
        return Ok(());
    }
    for (index, command) in commands.iter().enumerate() {
        if index != 0 {
            println!();
        }
        println!("$ {}", command.command);
        println!("{}", format_command_status(command));
        println!("\nstdout:\n{}", empty_marker(&command.stdout));
        if command.stdout_truncated {
            println!("[stdout capture truncated]");
        }
        println!("\nstderr:\n{}", empty_marker(&command.stderr));
        if command.stderr_truncated {
            println!("[stderr capture truncated]");
        }
    }
    Ok(())
}

fn empty_marker(value: &str) -> &str {
    if value.is_empty() { "<empty>" } else { value }
}

fn usage_error(message: impl Into<String>) -> CliError {
    CliError::Usage {
        message: message.into(),
    }
}

fn session_backend_error(error: ReplBackendError) -> CliError {
    CliError::Session {
        message: error.to_string(),
    }
}

fn encode_cli_json(value: &impl serde::Serialize) -> Result<String, CliError> {
    serde_json::to_string(value).map_err(|error| CliError::Io {
        message: format!("could not encode JSON output: {error}"),
    })
}

fn run_session(args: CliSessionArgs, harness: Harness, shared: SharedArgs) -> Result<u8, CliError> {
    let CliSessionArgs {
        prompt,
        model,
        max_steps,
        environment_discovery,
        discovery,
        persistence,
        jsonl,
    } = args;
    let harness = if environment_discovery {
        harness
    } else {
        harness.with_environment_discovery(false)
    };
    if persistence.ephemeral && shared.session_store.is_some() {
        return Err(usage_error("--ephemeral conflicts with --session-store"));
    }
    let prompt = one_shot_prompt(prompt)?;
    let (session_store, session_request) = persistence.resolve(shared.session_store)?;
    let model = model.resolve()?;
    let workspace = shared.workspace.unwrap_or_else(|| PathBuf::from("."));
    let skills = discovery.selector()?;
    let factory_skills = skills.clone();
    let factory_skill_dirs = discovery.skill_dirs.clone();
    let session =
        harness.session_with_skills(&workspace, model.profile(), skills, discovery.skill_dirs)?;
    let workspace_root = session.workspace_root().to_path_buf();
    let selection =
        resolve_session_request(session_store.as_deref(), &workspace_root, session_request)?;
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
            .session_with_skills(
                &workspace_root,
                factory_model.profile(),
                factory_skills.clone(),
                factory_skill_dirs.clone(),
            )
            .map_err(|error| error.to_string())?;
        Ok(factory_model.interactive_agent(session))
    });
    let mut backend = match session_store {
        Some(path) => match selection {
            ResolvedSessionRequest::Fresh { name: Some(name) } => {
                Ok(backend.with_fresh_named_session_store(path, name))
            }
            ResolvedSessionRequest::Fresh { name: None } => {
                Ok(backend.with_fresh_session_store(path))
            }
            ResolvedSessionRequest::Resume { id } => backend.with_named_session_store(path, id),
        }
        .map_err(session_backend_error)?,
        None => backend,
    };
    let _signal =
        signal_hook::flag::register(signal_hook::consts::SIGINT, backend.cancellation_flag())
            .map_err(|error| CliError::Io {
                message: format!("could not install cancellation handler: {error}"),
            })?;
    let mut session = ReplSession::new(header, backend.session_display_name(), backend.next_turn());
    let mut output = ReplCliOutput::new(session.next_turn(), jsonl);

    if let Some(prompt) = prompt {
        let display_prompt = prompt.clone();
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

    let mut terminal = TerminalRepl::with_skill_names(&backend.skill_names());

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
                    Ok(BackendAction::SessionChanged(_name)) => {
                        session.set_session_name(backend.session_display_name());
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

fn one_shot_prompt(prompt: Option<String>) -> Result<Option<String>, CliError> {
    if io::stdin().is_terminal() {
        return Ok(prompt);
    }
    let mut context = String::new();
    io::stdin()
        .read_to_string(&mut context)
        .map_err(|error| CliError::Io {
            message: error.to_string(),
        })?;
    let Some(instruction) = prompt else {
        return Ok(Some(context));
    };
    if context.is_empty() {
        return Ok(Some(instruction));
    }
    Ok(Some(format!(
        "{instruction}\n\nInput from stdin:\n{context}"
    )))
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
