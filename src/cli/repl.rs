//! Runs the interactive session and the one-shot prompt.
//!
//! The runner resolves arguments into a launch, opens the host on the
//! selected session, and then either submits one prompt or reads events from
//! the terminal until the person quits.

use std::io::{self, IsTerminal, Read as _, Write as _};
use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::Args;

use crate::host::{InteractiveAgent, InteractiveConfig, InteractiveHost};
use crate::interpreter::{
    InterpreterEvent, InterpreterOutcome, InterpreterRequest, SessionHost, StepBudget, TurnOutcome,
};
use crate::ui::line::{
    DetailHint, LineAction, PresentationMode, ReplEvent, ReplSession, TerminalHost, TerminalRepl,
};

use super::args::SharedArgs;
use super::output::{CliOutput, submit_interpreter_request};
use super::{CliError, session_backend_error, usage_error};

/// Everything the root command accepts when it runs a session.
#[derive(Debug, Args)]
pub(super) struct CliSessionArgs {
    #[arg(
        value_name = "PROMPT",
        help = "Prompt to run; omit for interactive mode",
        long_help = "Prompt to run; omit for interactive mode.\n\nA given prompt is sent as is and stdin is never read, so a pipe that stays open cannot block the run. Pass `-` to read the prompt from stdin. Without a prompt, redirected stdin is read in full as one prompt."
    )]
    pub(super) prompt: Option<String>,
    #[arg(
        long,
        value_name = "N",
        help_heading = "Agent behavior",
        help = "Limit model calls for one submission; unlimited when omitted"
    )]
    pub(super) max_steps: Option<NonZeroUsize>,
    #[arg(
        long,
        value_name = "SLUG",
        help_heading = "Agent behavior",
        help = "Run as an agent declared in the workspace's agents directory"
    )]
    pub(super) agent: Option<String>,
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "agent",
        help_heading = "Agent behavior",
        help = "Replace the built-in agent's instructions with the file's contents"
    )]
    pub(super) instructions: Option<PathBuf>,
    #[command(flatten)]
    pub(super) persistence: PersistenceArgs,
    #[arg(
        long = "jsonl",
        help_heading = "Output",
        help = "Emit versioned newline-delimited runtime events"
    )]
    pub(super) jsonl: bool,
}

/// Which session the run opens.
#[derive(Debug, Args)]
pub(super) struct PersistenceArgs {
    #[arg(
        long,
        value_name = "SESSION",
        conflicts_with_all = ["ephemeral", "continue_session"],
        help_heading = "Sessions",
        help = "Resume a session by its full or short ID"
    )]
    pub(super) resume: Option<String>,
    #[arg(
        long = "continue",
        conflicts_with_all = ["ephemeral", "resume"],
        help_heading = "Sessions",
        help = "Resume the most recently active session in this workspace"
    )]
    pub(super) continue_session: bool,
    #[arg(
        long,
        conflicts_with_all = ["ephemeral", "resume", "continue_session", "name", "jsonl"],
        help_heading = "Sessions",
        help = "Pick a session from a numbered list before starting"
    )]
    pub(super) choose: bool,
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["ephemeral", "resume", "continue_session"],
        help_heading = "Sessions",
        help = "Name the new session so it can be resumed by name"
    )]
    pub(super) name: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["session_store", "resume", "continue_session", "name", "choose"],
        help_heading = "Sessions",
        help = "Keep this run's sessions in a temporary database that is discarded on exit"
    )]
    pub(super) ephemeral: bool,
    #[arg(
        long,
        conflicts_with = "attach",
        help_heading = "Runtime",
        help = "Run the runtime in this process even if a server is serving the database"
    )]
    pub(super) local: bool,
    #[arg(
        long,
        value_name = "SOCKET",
        help_heading = "Runtime",
        help = "Attach to the server listening on this socket instead of the default"
    )]
    pub(super) attach: Option<PathBuf>,
}

enum SessionRequest {
    Fresh,
    Continue,
    Resume(String),
}

impl PersistenceArgs {
    fn request(&self) -> SessionRequest {
        if self.continue_session {
            return SessionRequest::Continue;
        }
        match &self.resume {
            Some(query) => SessionRequest::Resume(query.clone()),
            None => SessionRequest::Fresh,
        }
    }
}

/// Everything resolved from the command line before the host exists.
struct SessionLaunch {
    prompt: Option<String>,
    workspace: PathBuf,
    database: PathBuf,
    ephemeral: Option<tempfile::TempDir>,
    agent: InteractiveAgent,
    session: SessionRequest,
    name: Option<String>,
    step_budget: StepBudget,
    jsonl: bool,
    runtime: RuntimeChoice,
}

/// Where the session's turns run.
enum RuntimeChoice {
    /// Attach to a server when one serves the database, else run locally.
    Automatic,
    /// Run locally; a served database is an error.
    Local,
    /// Attach to this socket.
    Attach(PathBuf),
}

pub(super) fn run_session(args: CliSessionArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let launch = resolve_launch(args, shared)?;
    let jsonl = launch.jsonl;
    let prompt = launch.prompt.clone();
    let persistent = launch.ephemeral.is_none();
    let (mut backend, header) = open_host(launch)?;
    let _signal =
        signal_hook::flag::register(signal_hook::consts::SIGINT, backend.cancellation_flag())
            .map_err(|error| CliError::Io {
                message: format!("could not install cancellation handler: {error}"),
            })?;
    let hint = match (&prompt, persistent) {
        (None, _persistent) => DetailHint::ReplShow,
        (Some(_prompt), false) => DetailHint::Omitted,
        (Some(_prompt), true) => DetailHint::SessionsShow {
            session: backend.session_name().to_owned(),
        },
    };
    let mut session = ReplSession::new(header, backend.next_turn());
    let mut output = CliOutput::new(session.next_turn(), jsonl, hint);
    let exit_code = match prompt {
        Some(prompt) => run_one_shot(&mut backend, &mut session, &mut output, prompt)?,
        None => {
            run_interactive(&mut backend, &mut session, &mut output)?;
            0
        }
    };
    output.finish()?;
    Ok(exit_code)
}

fn resolve_launch(args: CliSessionArgs, shared: SharedArgs) -> Result<SessionLaunch, CliError> {
    let CliSessionArgs {
        prompt,
        max_steps,
        agent,
        instructions,
        persistence,
        jsonl,
    } = args;
    if persistence.ephemeral && shared.session_store.is_some() {
        return Err(usage_error("--ephemeral conflicts with --session-store"));
    }
    if let Some(workspace) = &shared.workspace {
        require_workspace_directory(workspace)?;
    }
    let prompt = one_shot_prompt(prompt)?;
    let mut session = persistence.request();
    let name = persistence.name.clone();
    let runtime = match (persistence.local, persistence.attach.clone()) {
        (true, _attach) => RuntimeChoice::Local,
        (false, Some(socket)) => RuntimeChoice::Attach(socket),
        (false, None) => RuntimeChoice::Automatic,
    };
    let (database, ephemeral) = if persistence.ephemeral {
        let directory = tempfile::tempdir().map_err(|error| CliError::Io {
            message: format!("could not create an ephemeral runtime directory: {error}"),
        })?;
        (directory.path().join("ansi.sqlite"), Some(directory))
    } else {
        match shared.session_store {
            Some(database) => (database, None),
            None => (default_runtime_database()?, None),
        }
    };
    if persistence.choose {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(usage_error(
                "--choose requires a terminal; pass --resume SESSION instead",
            ));
        }
        let workspace = super::inspect::canonical_workspace(shared.workspace.as_deref())?;
        let sessions = super::inspect::recent_sessions(&database, &workspace)?;
        let chosen = super::inspect::choose_session(
            &sessions,
            &mut io::stdin().lock(),
            &mut io::stdout().lock(),
        )?;
        session = SessionRequest::Resume(chosen);
    }
    let instructions = match instructions {
        Some(path) => Some(
            std::fs::read_to_string(&path).map_err(|error| CliError::Io {
                message: format!("could not read instructions {}: {error}", path.display()),
            })?,
        ),
        None => None,
    };
    let agent = match agent {
        Some(slug) => InteractiveAgent::Declared(slug),
        None => InteractiveAgent::BuiltIn { instructions },
    };
    let step_budget = match max_steps {
        Some(limit) => StepBudget::Limited(limit),
        None => StepBudget::Unlimited,
    };
    Ok(SessionLaunch {
        prompt,
        workspace: shared.workspace.unwrap_or_else(|| PathBuf::from(".")),
        database,
        ephemeral,
        agent,
        session,
        name,
        step_budget,
        jsonl,
        runtime,
    })
}

/// Opens the host on the requested session and returns the prompt header.
fn open_host(launch: SessionLaunch) -> Result<(InteractiveHost, String), CliError> {
    let SessionLaunch {
        prompt: _prompt,
        workspace,
        database,
        ephemeral,
        agent,
        session,
        name,
        step_budget,
        jsonl: _jsonl,
        runtime,
    } = launch;
    let resume = match &session {
        SessionRequest::Resume(query) => Some(query.clone()),
        SessionRequest::Fresh | SessionRequest::Continue => None,
    };
    let socket = match runtime {
        RuntimeChoice::Attach(socket) => Some(socket),
        RuntimeChoice::Local => {
            refuse_served_database(&database)?;
            None
        }
        RuntimeChoice::Automatic => served_socket(&database)?,
    };
    let config = InteractiveConfig {
        workspace,
        database,
        agent,
        session: resume,
        name,
        step_budget,
    };
    let host = match &socket {
        Some(socket) => InteractiveHost::attach(config, socket),
        None => InteractiveHost::open(config),
    };
    let mut host = host
        .map_err(session_backend_error)?
        .with_host(TerminalHost::new());
    if let SessionRequest::Continue = session {
        let resumed = host.resume_latest().map_err(session_backend_error)?;
        if resumed.is_none() {
            return Err(usage_error(
                "no sessions exist in this workspace yet; run ansi without --continue to start one",
            ));
        }
    }
    let mut header = host.workspace().display().to_string();
    if let Some(model) = host.model_name() {
        header.push_str(&format!(" · {model}"));
    }
    if host.agent_slug() != crate::host::INTERACTIVE_AGENT {
        header.push_str(&format!(" · {}", host.agent_slug()));
    }
    if host.backend_description() != "local" {
        header.push_str(&format!(" · {}", host.backend_description()));
    }
    Ok((host.keep(ephemeral), header))
}

/// Returns the server socket when a server serves this database.
fn served_socket(database: &std::path::Path) -> Result<Option<PathBuf>, CliError> {
    let state_dir = database
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let paths = crate::host::runtime_services::RuntimePaths::new(state_dir);
    if paths.dispatch() != database {
        return Ok(None);
    }
    let held =
        super::serve::lease_is_held(&paths).map_err(|error| CliError::Io { message: error })?;
    if !held {
        return Ok(None);
    }
    let metadata =
        crate::host::runtime_services::RuntimeMetadata::read(&paths).map_err(|error| {
            CliError::Io {
                message: error.to_string(),
            }
        })?;
    Ok(metadata
        .map(|metadata| metadata.socket)
        .filter(|socket| socket.exists()))
}

fn run_one_shot(
    backend: &mut dyn SessionHost,
    session: &mut ReplSession,
    output: &mut CliOutput,
    prompt: String,
) -> Result<u8, CliError> {
    if output.is_human() {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{}\n", session.display_header())?;
        writeln!(stdout, "{} │ {prompt}", session.next_turn())?;
        stdout.flush()?;
    }
    let action = submit_interpreter_request(
        backend,
        InterpreterRequest::Text(prompt),
        Some(session.next_turn()),
        session.next_turn(),
        output,
    )?;
    session.set_next_turn(backend.next_turn());
    let exit_code = match &action {
        Ok(InterpreterOutcome::Continue | InterpreterOutcome::SessionChanged(_)) => 0,
        Err(_error) => 1,
    };
    output.finish()?;
    if output.is_human() {
        render_resume_guidance(backend.session_display_name());
    }
    Ok(exit_code)
}

fn run_interactive(
    backend: &mut dyn SessionHost,
    session: &mut ReplSession,
    output: &mut CliOutput,
) -> Result<(), CliError> {
    let mut terminal = TerminalRepl::with_skill_names(&backend.skill_names());
    loop {
        let event = terminal.read_event(session).map_err(terminal_input_error)?;
        match event {
            ReplEvent::Submitted(submission) => {
                let turn = submission.turn();
                let request = match submission.into_input().into_action() {
                    LineAction::Quit => return Ok(()),
                    LineAction::ShowHelp(help) => {
                        output.begin_submission(
                            turn.unwrap_or(session.next_turn()),
                            PresentationMode::Detailed,
                        )?;
                        output.render(&InterpreterEvent::Notice(help))?;
                        output.finish_turn(TurnOutcome::Succeeded)?;
                        continue;
                    }
                    LineAction::Submit(request) => request,
                    LineAction::NoticeAndSubmit { notice, request } => {
                        output.render(&InterpreterEvent::Notice(notice))?;
                        request
                    }
                };
                let action = submit_interpreter_request(
                    backend,
                    request,
                    turn,
                    session.next_turn(),
                    output,
                )?;
                session.set_next_turn(backend.next_turn());
                if let Ok(InterpreterOutcome::SessionChanged(_name)) = &action {
                    session.set_context(backend.session_display_name());
                }
            }
            ReplEvent::InputCancelled => {}
            ReplEvent::CancelRequested => {
                backend.cancel();
                output.render(&InterpreterEvent::Status(
                    "cancellation requested".to_owned(),
                ))?;
            }
            ReplEvent::QuitRequested => return Ok(()),
            ReplEvent::ParseError(error) => {
                output.render(&InterpreterEvent::Error(error.to_string()))?;
            }
        }
    }
}

fn render_resume_guidance(session: &str) {
    println!("\nSession {session}.\nResume it with: ansi --resume {session}");
}

/// Resolves the one-shot prompt from the argument and, only when asked, stdin.
///
/// A given prompt never touches stdin: reading a pipe that a caller keeps
/// open would block forever. Stdin is the prompt only when the argument is
/// `-` or absent, and then an empty stdin is a usage error rather than an
/// empty submission.
fn one_shot_prompt(prompt: Option<String>) -> Result<Option<String>, CliError> {
    match prompt.as_deref() {
        Some("-") => {}
        Some(_prompt) => return Ok(prompt),
        None => {
            if io::stdin().is_terminal() {
                return Ok(None);
            }
        }
    }
    let mut context = String::new();
    io::stdin().read_to_string(&mut context)?;
    if context.trim().is_empty() {
        return Err(usage_error(match prompt {
            Some(_dash) => "prompt `-` reads stdin, but stdin is empty",
            None => "no prompt given and stdin is empty",
        }));
    }
    Ok(Some(context))
}

fn require_workspace_directory(workspace: &std::path::Path) -> Result<(), CliError> {
    if workspace.is_dir() {
        return Ok(());
    }
    let reason = if workspace.exists() {
        "is not a directory"
    } else {
        "does not exist"
    };
    Err(usage_error(format!(
        "--workspace {} {reason}",
        workspace.display()
    )))
}

/// A REPL runs its own runtime actor; two actors on one database would
/// compete for the same queue, so a database that `ansi serve` owns is
/// refused until the REPL can attach to the server instead.
fn refuse_served_database(database: &std::path::Path) -> Result<(), CliError> {
    let state_dir = database
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let paths = crate::host::runtime_services::RuntimePaths::new(state_dir);
    if paths.dispatch() != database {
        return Ok(());
    }
    let held =
        super::serve::lease_is_held(&paths).map_err(|error| CliError::Io { message: error })?;
    if held {
        return Err(usage_error(format!(
            "a runtime is serving {}; drop --local to attach to it, stop it with `ansi stop`, or pass --session-store PATH to use another database",
            database.display()
        )));
    }
    Ok(())
}

/// Returns the shared runtime database every workspace uses by default.
fn default_runtime_database() -> Result<PathBuf, CliError> {
    let Some(home) = std::env::var_os("HOME") else {
        return Err(usage_error(
            "HOME is not set; pass --session-store to choose the runtime database",
        ));
    };
    Ok(PathBuf::from(home).join(".ansi").join("ansi.sqlite"))
}

fn terminal_input_error(error: impl std::fmt::Display) -> CliError {
    CliError::Io {
        message: error.to_string(),
    }
}
