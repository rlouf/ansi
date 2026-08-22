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
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use serde_json::json;

use crate::provider::codex::{ChatGptCodexConfig, ChatGptCodexModel, CodexAuthError};
use crate::provider::conversation::Conversation;
use crate::provider::model::{
    BearerToken, CancellationToken, ConversationModel, ModelConfigError, ModelError,
    ModelEventSink, ModelGeneration, ModelRequestMode, ModelToolDefinition,
    OpenAiChatCompletionsConfig, OpenAiChatCompletionsModel, ProviderRequest, ReasoningEffort,
};
use crate::repl::{
    AnsiAgentBackend, BackendAction, DEFAULT_COMMAND_COLUMNS, HumanTurnPresenter, ModelStepBudget,
    OutputStyle, PresentationMode, ReplBackend, ReplBackendError, ReplEvent, ReplInput, ReplOutput,
    ReplSession, TerminalRepl, TurnCompletion, command_preview,
};
use crate::runtime::agent::{CodingAgent, CodingAgentError};
use crate::runtime::harness::{Harness, HarnessError, HarnessSession, SessionEnvironment};
use crate::skill::{
    SkillCatalogSnapshot, SkillDiagnostic, SkillDiagnosticSeverity, SkillDiscoveryPolicy,
    SkillError, SkillManifest, SkillScope, SkillSelector, discover_skills,
};
use crate::store::session::{
    SessionSummary, list_sessions, rebuild_store, rename_session, resolve_session,
    short_session_id, validate_session_name, verify_store,
};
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
        value_name = "PATH",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    session_store: Option<PathBuf>,
    #[arg(long, help = "Emit JSON instead of human-readable output")]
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
    #[command(flatten)]
    discovery: SkillDiscoveryArgs,
    #[command(flatten)]
    persistence: PersistenceArgs,
    #[arg(long, help = "Emit newline-delimited structured events")]
    json: bool,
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
        value_name = "PATH",
        conflicts_with = "ephemeral",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    session_store: Option<PathBuf>,
    #[arg(
        long,
        value_name = "SESSION",
        num_args = 0..=1,
        conflicts_with_all = ["ephemeral", "continue_session", "name"],
        help = "Resume by ID or name; omit the value to choose interactively"
    )]
    resume: Option<Option<String>>,
    #[arg(
        long = "continue",
        conflicts_with_all = ["ephemeral", "resume", "name"],
        help = "Resume the most recently updated session in this workspace"
    )]
    continue_session: bool,
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["ephemeral", "resume", "continue_session"],
        help = "Give a new session a workspace-local name"
    )]
    name: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["session_store", "resume", "continue_session", "name"],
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
    #[arg(
        long,
        value_name = "PATH",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    session_store: Option<PathBuf>,
    #[arg(long, help = "Emit JSON instead of the human-readable list")]
    json: bool,
    #[command(subcommand)]
    command: Option<SessionsCommand>,
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// Assigns a workspace-local name to a stored session.
    Rename(SessionRenameArgs),
}

#[derive(Debug, Args)]
struct SessionRenameArgs {
    #[arg(value_name = "SESSION", help = "Session ID, short ID, or name")]
    session: String,
    #[arg(value_name = "NAME", help = "New workspace-local name")]
    name: String,
}

enum SessionRequest {
    Fresh { name: Option<String> },
    Continue,
    Resume { query: Option<String> },
}

impl PersistenceArgs {
    fn resolve(self) -> Result<(Option<PathBuf>, SessionRequest), CliError> {
        if self.ephemeral {
            return Ok((None, SessionRequest::Fresh { name: None }));
        }
        let request = if self.continue_session {
            SessionRequest::Continue
        } else {
            match self.resume {
                Some(query) => SessionRequest::Resume { query },
                None => SessionRequest::Fresh { name: self.name },
            }
        };
        let path = session_store_path(self.session_store, DirectoryCreation::Create)?;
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
    Session { message: String },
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
        Some(default) => argument.help(format!("Agent behavior profile [default: {default}]")),
        None => argument.help("Agent behavior profile (required by this ansi build)"),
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
        Some(Command::Sessions(args)) => run_sessions(args),
        Some(Command::Skills(args)) => run_skills(args),
        Some(Command::Store(args)) => run_store(args),
        None => run_session(cli.session, harness),
    }
}

fn run_store(args: StoreArgs) -> Result<u8, CliError> {
    let path = session_store_path(args.session_store, DirectoryCreation::Preserve)?;
    match args.command {
        StoreCommand::Verify => {
            let report = verify_store(&path).map_err(session_backend_error)?;
            if args.json {
                println!(
                    "{}",
                    encode_cli_json(&json!({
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

fn run_skills(args: SkillsArgs) -> Result<u8, CliError> {
    let SkillsArgs { command } = args;
    match command {
        SkillsCommand::List(list) => {
            let SkillListArgs { discovery, json } = list;
            let workspace = canonical_workspace()?;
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
            let workspace = canonical_workspace()?;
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

fn canonical_workspace() -> Result<PathBuf, CliError> {
    fs::canonicalize(".").map_err(|error| CliError::Io {
        message: format!("could not resolve current workspace: {error}"),
    })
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

fn run_sessions(args: SessionsArgs) -> Result<u8, CliError> {
    let path = session_store_path(args.session_store, DirectoryCreation::Preserve)?;
    let workspace_root = fs::canonicalize(".").map_err(|error| CliError::Io {
        message: format!("could not resolve current workspace: {error}"),
    })?;
    let summaries = list_sessions(&path, &workspace_root).map_err(session_backend_error)?;
    match args.command {
        Some(SessionsCommand::Rename(rename)) => {
            let session = resolve_session_query(&summaries, &rename.session)?;
            rename_session(&path, &workspace_root, &session.id, &rename.name)
                .map_err(session_backend_error)?;
            if args.json {
                println!(
                    "{}",
                    encode_cli_json(&json!({
                        "id": session.id,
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
        None => render_session_catalog(&summaries, args.json)?,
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
        SessionRequest::Resume { query: Some(query) } => {
            let summaries = load_requested_sessions(path, workspace_root)?;
            let summary = resolve_session_query(&summaries, &query)?;
            Ok(ResolvedSessionRequest::Resume {
                id: summary.id.clone(),
            })
        }
        SessionRequest::Resume { query: None } => {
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

fn render_session_catalog(summaries: &[SessionSummary], json_output: bool) -> Result<(), CliError> {
    if json_output {
        let mut values = Vec::new();
        for summary in summaries {
            values.push(json!({
                "id": summary.id,
                "name": summary.name,
                "preview": summary.preview,
                "updated_at_millis": summary.updated_at_millis,
                "last_event": summary.last_event,
            }));
        }
        println!("{}", encode_cli_json(&values)?);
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

fn run_session(args: CliSessionArgs, harness: Harness) -> Result<u8, CliError> {
    let CliSessionArgs {
        prompt,
        model,
        max_steps,
        discovery,
        persistence,
        json,
    } = args;
    let (session_store, session_request) = persistence.resolve()?;
    let model = model.resolve()?;
    let skills = discovery.selector()?;
    let factory_skills = skills.clone();
    let factory_skill_dirs = discovery.skill_dirs.clone();
    let session =
        harness.session_with_skills(".", model.profile(), skills, discovery.skill_dirs)?;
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
