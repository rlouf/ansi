//! Binary CLI composition, provider selection, and event rendering.

mod model;
mod sessions;
mod skills;

use self::model::ModelArgs;
use self::sessions::{
    canonical_workspace, encode_cli_json, run_session, run_sessions, runtime_output_value,
    session_backend_error, usage_error,
};
use self::skills::{run_skills, skill_usage};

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
    about = "A terminal coding agent for interactive and one-shot work",
    long_about = "ANSI is a terminal coding agent for interactive and one-shot work.\n\nRun it without a prompt to start an interactive session, or provide a prompt for one submission. Administrative commands inspect sessions, skills, and the durable store without starting the agent.",
    after_long_help = "Examples:\n  ansi\n  ansi 'Explain this repository'\n  ansi --continue\n  ansi sessions list\n  ansi skills list\n\nRun `ansi <COMMAND> --help` for command-specific workflows.",
    override_usage = "ansi [OPTIONS]\n       ansi [OPTIONS] 'PROMPT'\n       ansi <COMMAND> [OPTIONS]",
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
        value_name = "PATH",
        help_heading = "Environment and integrations",
        help = "Select the workspace without changing the invoking shell directory"
    )]
    workspace: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PATH",
        help_heading = "Sessions",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    session_store: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(
        about = "Generate a shell completion script",
        long_about = "Generate ANSI command and option completions for a supported shell.",
        after_long_help = "Examples:\n  ansi completions bash > ~/.local/share/bash-completion/completions/ansi\n  ansi completions fish > ~/.config/fish/completions/ansi.fish\n  ansi completions zsh > ~/.zfunc/_ansi\n  ansi completions powershell > ansi.ps1\n\nBash scripts may also be loaded for the current shell with:\n  source <(ansi completions bash)"
    )]
    Completions(CompletionArgs),
    #[command(
        about = "List and manage sessions for the current workspace",
        long_about = "Sessions preserve agent conversations for one workspace. List them, inspect recorded turns and model requests, assign memorable names, or remove a session namespace without running a model.",
        after_long_help = "Examples:\n  ansi sessions list\n  ansi sessions show NAME\n  ansi sessions rename OLD NEW\n  ansi sessions delete NAME"
    )]
    Sessions(SessionsArgs),
    #[command(
        about = "Verify or rebuild the durable content store",
        long_about = "The durable store keeps canonical content-addressed session graphs and disposable event indexes. Verification is read-only and checks hashes, links, derivations, indexes, and session projections. Rebuilding replaces only disposable indexes derived from canonical graphs; it does not rewrite canonical objects.",
        after_long_help = "Examples:\n  ansi store verify\n  ansi store verify --json\n  ansi store rebuild\n\nRun verification first. Rebuild only when verification reports an index or projection problem."
    )]
    Store(StoreArgs),
    #[command(
        about = "Inspect and validate discovered Agent Skills packages",
        long_about = "Skills are instruction packages discovered from explicit roots, project roots, and global roots, in that precedence order. Selection filters the merged catalog: `project` excludes global skills, `global` selects global skills, and `only:NAME[,NAME...]` selects exact effective names.\n\nUse `list` to discover selected skills, `show` to inspect one, and `validate` to check a package in isolation. Activate a selected skill in a prompt with `$skill-name`.",
        after_long_help = "Examples:\n  ansi skills list\n  ansi skills list --skills project\n  ansi skills show review\n  ansi skills validate .ansi/skills/review\n  ansi '$review Check this change'\n\nDiscovery order:\n  1. Each --skill-dir PATH (highest precedence)\n  2. .ansi/skills and .agents/skills from the workspace to its Git root\n  3. $HOME/.ansi/skills and $HOME/.agents/skills"
    )]
    Skills(SkillsArgs),
}

#[derive(Debug, Args)]
#[command(arg_required_else_help = true)]
struct SkillsArgs {
    #[arg(
        short = 'C',
        long,
        global = true,
        value_name = "PATH",
        help = "Select the workspace whose project skills are discovered"
    )]
    workspace: Option<PathBuf>,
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
        value_name = "PATH",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    session_store: Option<PathBuf>,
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
        help_heading = "Arguments",
        help = "Prompt to run; omit for interactive mode"
    )]
    prompt: Option<String>,
    #[command(flatten)]
    model: ModelArgs,
    #[arg(
        long,
        value_name = "N",
        help_heading = "Agent behavior",
        help = "Limit model/tool steps for one submission; unlimited when omitted"
    )]
    max_steps: Option<NonZeroUsize>,
    #[arg(
        long = "no-environment-discovery",
        action = clap::ArgAction::SetFalse,
        default_value_t = true,
        help_heading = "Environment and integrations",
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
        help_heading = "Output",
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
        help_heading = "Skills",
        help = "Select all, none, project, global, or exact only:NAME[,NAME...] skills"
    )]
    skills: String,
    #[arg(
        long = "skill-dir",
        value_name = "PATH",
        help_heading = "Skills",
        help = "Add a discovery root before project and global roots; repeatable"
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
        help_heading = "Sessions",
        help = "Resume by full ID, short ID, or name"
    )]
    resume: Option<String>,
    #[arg(
        long = "continue",
        conflicts_with_all = ["ephemeral", "resume", "choose_session", "name"],
        help_heading = "Sessions",
        help = "Resume the most recently updated session in this workspace"
    )]
    continue_session: bool,
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["ephemeral", "resume", "continue_session", "choose_session"],
        help_heading = "Sessions",
        help = "Give a new session a workspace-local name"
    )]
    name: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["ephemeral", "resume", "continue_session", "name"],
        help_heading = "Sessions",
        help = "Choose a stored session interactively"
    )]
    choose_session: bool,
    #[arg(
        long,
        conflicts_with_all = ["session_store", "resume", "continue_session", "choose_session", "name"],
        help_heading = "Sessions",
        help = "Disable session persistence for this invocation"
    )]
    ephemeral: bool,
}

#[derive(Debug, Args)]
struct CompletionArgs {
    #[arg(
        value_enum,
        value_name = "SHELL",
        help = "Shell whose completion script to generate"
    )]
    shell: Shell,
}

#[derive(Debug, Args)]
struct SessionsArgs {
    #[command(flatten)]
    scope: SessionCommandScope,
    #[arg(long, global = true, help = "Emit one versioned JSON document")]
    json: bool,
    #[command(subcommand)]
    command: Option<SessionsCommand>,
}

#[derive(Debug, Args)]
struct SessionCommandScope {
    #[arg(
        short = 'C',
        long,
        global = true,
        value_name = "PATH",
        help = "Select the workspace whose sessions are managed"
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
enum SessionsCommand {
    /// Lists sessions in descending update order.
    List,
    #[command(
        about = "Inspect one stored session without entering the REPL",
        long_about = "Inspect a stored session without running a model. With no view option, this shows session metadata and its submitted turns. Select `--turn N` or `--last` to replay a turn. Add `--output` for captured shell-command output, or `--request` for the last prepared model request. Use `--events` for event-oriented pagination.",
        after_long_help = "Examples:\n  ansi sessions show NAME\n  ansi sessions show NAME --turn 2\n  ansi sessions show NAME --last\n  ansi sessions show NAME --turn 2 --output\n  ansi sessions show NAME --last --request\n  ansi sessions show NAME --events --after 100 --limit 25"
    )]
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
    #[arg(
        long,
        value_name = "TURN",
        conflicts_with = "events",
        help = "Show one numbered submitted turn"
    )]
    turn: Option<u64>,
    #[arg(
        long,
        conflicts_with = "events",
        help = "Select the most recent submitted turn"
    )]
    last: bool,
    #[arg(
        long,
        requires = "turn_selector",
        conflicts_with_all = ["events", "request"],
        help = "Show captured shell-command output for the selected turn"
    )]
    output: bool,
    #[arg(
        long,
        conflicts_with = "events",
        help = "Show the last prepared model request, optionally within a selected turn"
    )]
    request: bool,
    #[arg(
        long,
        conflicts_with_all = ["turn", "last", "output", "request"],
        help = "List recorded events instead of the turn-oriented view"
    )]
    events: bool,
    #[arg(
        long,
        value_name = "EVENT",
        requires = "events",
        help = "Return events strictly after this event number"
    )]
    after: Option<u64>,
    #[arg(
        long,
        value_name = "N",
        requires = "events",
        help = "Limit the number of returned events"
    )]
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
    let arguments = env::args_os().collect::<Vec<_>>();
    let literal_prompt = arguments.iter().any(|argument| argument == "--");
    let matches = command.get_matches_from(arguments);
    let explicit_run_options = has_explicit_run_options(&matches);
    let cli = Cli::from_arg_matches(&matches).expect("clap matches must decode into the CLI");
    let result = protect_root_command_typos(&cli, literal_prompt)
        .and_then(|()| execute(cli, harness, explicit_run_options));
    let exit_code = match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            error.exit_code()
        }
    };
    ExitCode::from(exit_code)
}

fn protect_root_command_typos(cli: &Cli, literal_prompt: bool) -> Result<(), CliError> {
    if literal_prompt || cli.command.is_some() {
        return Ok(());
    }
    let Some(prompt) = cli.session.prompt.as_deref() else {
        return Ok(());
    };
    let mut suggestion = None;
    let mut best_distance = usize::MAX;
    for command in ["completions", "sessions", "skills", "store"] {
        let distance = edit_distance(prompt, command);
        if distance <= 2 && distance < best_distance {
            suggestion = Some(command);
            best_distance = distance;
        }
    }
    let Some(command) = suggestion else {
        return Ok(());
    };
    let prompt = shell_words::join([prompt]);
    Err(usage_error(format!(
        "Did you mean `ansi {command}`?\nTo send the text as a literal prompt, run `ansi -- {prompt}`."
    )))
}

fn edit_distance(left: &str, right: &str) -> usize {
    let left = left.chars().collect::<Vec<_>>();
    let right = right.chars().collect::<Vec<_>>();
    let mut previous = Vec::with_capacity(right.len().saturating_add(1));
    for index in 0..=right.len() {
        previous.push(index);
    }
    for (left_index, left_character) in left.iter().enumerate() {
        let mut current = Vec::with_capacity(right.len().saturating_add(1));
        current.push(left_index.saturating_add(1));
        for (right_index, right_character) in right.iter().enumerate() {
            let substitution = if left_character == right_character {
                previous[right_index]
            } else {
                previous[right_index].saturating_add(1)
            };
            let deletion = previous[right_index.saturating_add(1)].saturating_add(1);
            let insertion = current[right_index].saturating_add(1);
            current.push(substitution.min(deletion).min(insertion));
        }
        previous = current;
    }
    previous[right.len()]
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
            render_completion_guidance(args.shell);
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

fn scoped_path(
    root: Option<PathBuf>,
    command: Option<PathBuf>,
    option: &str,
) -> Result<Option<PathBuf>, CliError> {
    match (root, command) {
        (Some(root), Some(command)) if root == command => Ok(Some(root)),
        (Some(root), Some(command)) => Err(usage_error(format!(
            "{option} may be specified only once (received {} and {})",
            root.display(),
            command.display()
        ))),
        (Some(root), None) => Ok(Some(root)),
        (None, Some(command)) => Ok(Some(command)),
        (None, None) => Ok(None),
    }
}

fn render_completion_guidance(shell: Shell) {
    if !is_human_stdout() {
        return;
    }
    let shell = shell.to_string();
    let guidance = if shell == "bash" {
        "Install for future Bash shells:\n  ansi completions bash > ~/.local/share/bash-completion/completions/ansi\n\nLoad in this shell:\n  source <(ansi completions bash)"
    } else if shell == "elvish" {
        "Load in this Elvish shell:\n  eval (ansi completions elvish | slurp)"
    } else if shell == "fish" {
        "Install for future Fish shells:\n  ansi completions fish > ~/.config/fish/completions/ansi.fish"
    } else if shell == "powershell" {
        "Save and load in PowerShell:\n  ansi completions powershell > ansi.ps1\n  . ./ansi.ps1"
    } else if shell == "zsh" {
        "Install for future Zsh shells:\n  mkdir -p ~/.zfunc\n  ansi completions zsh > ~/.zfunc/_ansi\n  Add ~/.zfunc to fpath before running compinit."
    } else {
        "See `ansi completions --help` for installation guidance."
    };
    eprintln!("\n{guidance}");
}

fn is_human_stdout() -> bool {
    io::stdout().is_terminal()
}

fn is_human_stderr() -> bool {
    io::stderr().is_terminal()
}

fn run_store(args: StoreArgs, session_store: Option<PathBuf>) -> Result<u8, CliError> {
    let StoreArgs {
        session_store: command_session_store,
        json,
        command,
    } = args;
    let session_store = scoped_path(session_store, command_session_store, "--session-store")?;
    let path = session_store_path(session_store, DirectoryCreation::Preserve)?;
    match command {
        StoreCommand::Verify => {
            let report = verify_store(&path).map_err(session_backend_error)?;
            if json {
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
                if is_human_stdout() {
                    println!("\nThe durable store is consistent; no rebuild is needed.");
                }
            }
        }
        StoreCommand::Rebuild => {
            let report = rebuild_store(&path).map_err(session_backend_error)?;
            if json {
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
                if is_human_stdout() {
                    println!("\nNext step:\n  Verify the rebuilt indexes: ansi store verify");
                }
            }
        }
    }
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
