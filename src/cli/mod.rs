//! Binary CLI composition, provider selection, and event rendering.

mod args;
mod entry;
mod model;
mod output;
mod sessions;
mod skills;
mod store;

use self::args::{Cli, Command, SharedArgs};
use self::model::ModelArgs;
use self::output::{CliOutput, submit_interpreter_request};
use self::sessions::{
    canonical_workspace, encode_cli_json, run_session, run_sessions, runtime_output_value,
    session_backend_error, usage_error,
};
use self::skills::{run_skills, skill_usage};
use self::store::run_store;

pub use self::entry::{run_coding_cli, run_coding_cli_with};

use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal, Read as _, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

use chrono::Utc;
use clap::{ArgGroup, Args, Subcommand, ValueEnum};
use clap_complete::Shell;
use serde_json::{Value, json};

use crate::interpreter::projection::session_command_observations;
use crate::interpreter::{
    ActivityKind, CommandOutcome, Interpreter, InterpreterActivity, InterpreterBackend,
    InterpreterError, InterpreterEvent, InterpreterInspection, InterpreterOutcome,
    InterpreterRequest, RecordedOutput, StepBudget,
};
use crate::provider::codex::{ChatGptCodexConfig, ChatGptCodexModel, CodexAuthError};
use crate::provider::conversation::Conversation;
use crate::provider::model::{
    BearerToken, CancellationToken, ConversationModel, ModelConfigError, ModelError,
    ModelEventSink, ModelGeneration, ModelRequestMode, ModelToolDefinition,
    OpenAiChatCompletionsConfig, OpenAiChatCompletionsModel, ProviderRequest, ReasoningEffort,
};
use crate::runtime::agent::{CodingAgent, CodingAgentError};
use crate::runtime::harness::{Harness, HarnessError, HarnessSession, SessionEnvironment};
use crate::runtime::session::SessionEvent;
use crate::runtime::trajectory::ModelInvocation;
use crate::session::transcript::{SessionInput, TranscriptEntry};
use crate::skill::{
    SkillCatalogSnapshot, SkillDiagnostic, SkillDiagnosticSeverity, SkillDiscoveryPolicy,
    SkillError, SkillManifest, SkillScope, SkillSelector, discover_skills,
};
use crate::store::session::{
    SessionDeletion, SessionSnapshot, SessionSummary, delete_session, inspect_session,
    list_sessions, rename_session, resolve_session, short_session_id, validate_session_name,
};
use crate::surface::compiler::{
    BaselineSchemaCompiler, DynamicSchemaCompiler, SchemaConstraintMode, StaticSchemaCompiler,
};
use crate::ui::line::{
    DEFAULT_COMMAND_COLUMNS, HumanTurnPresenter, LineAction, OutputStyle, PresentationMode,
    ReplEvent, ReplSession, TerminalHost, TerminalRepl, TurnCompletion, command_preview,
};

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

fn is_human_stdout() -> bool {
    io::stdout().is_terminal()
}

fn is_human_stderr() -> bool {
    io::stderr().is_terminal()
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
