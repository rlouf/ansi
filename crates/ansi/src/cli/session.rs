//! Runs one prompt in the foreground: resolves the command line into a
//! launch, opens the host on the right session and runtime, and renders
//! the turn.

use std::env;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::args::{CliSessionArgs, PersistenceArgs, SharedArgs};
use super::output::{CliOutput, EventEncoding, submit_interpreter_request};
use super::{CliError, io_error, session_backend_error, usage_error};
use crate::interpreter::{InterpreterRequest, SessionHost, StepBudget, TurnOutcome};
use crate::ui::DetailHint;
use crate::ui::terminal::{TurnHeader, read_prompt_input};
use ansi_frontend::SessionRequest;
use ansi_frontend::{InteractiveAgent, InteractiveConfig, InteractiveHost, Selection};

pub(super) enum SessionChoice {
    Fresh,
    Continue,
    Resume(String),
}

trait Persistence {
    fn request(&self) -> SessionChoice;
    fn runtime(&self) -> RuntimeChoice;
}
impl Persistence for PersistenceArgs {
    fn request(&self) -> SessionChoice {
        if self.continue_session {
            return SessionChoice::Continue;
        }
        match &self.resume {
            Some(query) => SessionChoice::Resume(query.clone()),
            None => SessionChoice::Fresh,
        }
    }

    fn runtime(&self) -> RuntimeChoice {
        if self.ephemeral {
            RuntimeChoice::Ephemeral
        } else {
            RuntimeChoice::Automatic
        }
    }
}

/// Everything resolved from the command line before the host exists.
pub(super) struct SessionLaunch {
    pub(super) input: Option<String>,
    pub(super) workspace: PathBuf,
    pub(super) database: PathBuf,
    pub(super) ephemeral: Option<tempfile::TempDir>,
    pub(super) agent: InteractiveAgent,
    pub(super) model: Option<ansi_manifest::ModelSpec>,
    pub(super) session: SessionChoice,
    pub(super) name: Option<String>,
    pub(super) step_budget: StepBudget,
    pub(super) runtime: RuntimeChoice,
}

/// What the run will do once the host is open.
pub(super) struct TurnRequest {
    pub(super) prompt: Option<String>,
    pub(super) format: EventEncoding,
}

/// Where the session's turns run.
pub(super) enum RuntimeChoice {
    /// Attach to a server when one serves the database, else run locally.
    Automatic,
    /// Run a private runtime with a temporary database.
    Ephemeral,
}

pub(super) fn spawn(
    args: super::args::SpawnArgs,
    mut session: CliSessionArgs,
    shared: SharedArgs,
) -> Result<u8, CliError> {
    session.prompt = Some(args.prompt);
    session.persistence.name = args.name;
    session.agent = args.agent;
    session.model = args.model;
    let cancelled = AtomicBool::new(false);
    let (mut launch, turn) = resolve_launch(session, shared, &cancelled)?;
    launch.runtime = RuntimeChoice::Automatic;
    let (mut backend, _header) = open_host(launch)?;
    backend
        .submit_text(turn.prompt.ok_or_else(|| usage_error("provide a prompt"))?)
        .map_err(session_backend_error)?;
    println!("{}", backend.session_name());
    Ok(0)
}

/// Runs one prompt in the foreground on the requested session.
pub(super) fn run_session(mut args: CliSessionArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if args.persistence.resume.as_deref() == Some("") {
        let Some(selected) = super::inspect::pick_workspace_session(&shared, "Resume session")?
        else {
            return Ok(130);
        };
        args.persistence.resume = Some(selected);
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let input_signal = CancellationSignal::register(
        Arc::clone(&cancelled),
        Arc::clone(&received),
        Signals::Interrupt,
    )?;
    let (launch, turn) = match resolve_launch(args, shared, &cancelled) {
        Ok(launch) => launch,
        Err(_error) if cancelled.load(Ordering::SeqCst) => {
            return Ok(interruption_exit_code(&received));
        }
        Err(error) => return Err(error),
    };
    if cancelled.load(Ordering::SeqCst) {
        return Ok(interruption_exit_code(&received));
    }
    let format = turn.format;
    let interactive = io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && match format {
            EventEncoding::Rendered => true,
            EventEncoding::JsonLines => false,
        }
        && turn.prompt.is_none();
    let prompt = turn.prompt;
    let (mut backend, header) = open_host(launch)?;
    let _signal = CancellationSignal::register(
        backend.cancellation_flag(),
        Arc::clone(&received),
        Signals::Interrupt,
    )?;
    drop(input_signal);
    if cancelled.load(Ordering::SeqCst) {
        return Ok(interruption_exit_code(&received));
    }
    let next_turn = backend.next_turn();
    let mut output = if interactive {
        CliOutput::new(next_turn, format, DetailHint::ReplShow)
    } else {
        CliOutput::one_shot(next_turn, format)
    };
    if interactive {
        let workspace_path = backend.workspace().to_path_buf();
        let frontend = backend.frontend_id().to_owned();
        let journal = backend.observer_journal().map_err(session_backend_error)?;
        ansi_cli::cli::repl::run_interactive(
            &mut backend,
            Some(&workspace_path),
            header.to_string(),
            &mut output,
            prompt,
            &received,
            |selected| {
                Ok(Some(Box::new(super::observer::Observer::new(
                    journal, &frontend, selected,
                )?)))
            },
        )?;
        output.finish()?;
        return Ok(0);
    }
    let prompt =
        prompt.ok_or_else(|| usage_error("provide a quoted prompt or run ansi in a terminal"))?;
    let exit_code = run_one_shot(&mut backend, &mut output, prompt)?;
    output.finish()?;
    if received.load(Ordering::SeqCst) != 0 {
        return Ok(interruption_exit_code(&received));
    }
    Ok(exit_code)
}

pub(super) fn resolve_launch(
    args: CliSessionArgs,
    shared: SharedArgs,
    cancelled: &AtomicBool,
) -> Result<(SessionLaunch, TurnRequest), CliError> {
    let CliSessionArgs {
        prompt,
        max_steps,
        agent,
        model,
        instructions,
        raw,
        persistence,
        jsonl,
    } = args;
    if persistence.ephemeral && shared.session_store.is_some() {
        return Err(usage_error("--ephemeral conflicts with --session-store"));
    }
    if let Some(workspace) = &shared.workspace {
        require_workspace_directory(workspace)?;
    }
    let PromptInput {
        prompt,
        evidence: input,
    } = resolve_prompt_input(prompt, io::stdin().is_terminal(), || {
        read_prompt_input(&mut io::stdin().lock(), cancelled)
    })?;
    let (database, ephemeral) = session_database(&persistence, &shared)?;
    let session = persistence.request();
    let instructions = match instructions {
        Some(path) => Some(read_instructions(&path)?),
        None => None,
    };
    let agent = match agent {
        Some(slug) => InteractiveAgent::Declared(slug),
        None if raw => InteractiveAgent::Raw { instructions },
        None => InteractiveAgent::BuiltIn { instructions },
    };
    let step_budget = match max_steps {
        Some(limit) => StepBudget::Limited(limit),
        None => StepBudget::Unlimited,
    };
    let runtime = persistence.runtime();
    let launch = SessionLaunch {
        input,
        workspace: shared.workspace.unwrap_or_else(|| PathBuf::from(".")),
        database,
        ephemeral,
        agent,
        model: model.map(ansi_manifest::ModelSpec::new),
        session,
        name: persistence.name,
        step_budget,
        runtime,
    };
    let turn = TurnRequest {
        prompt,
        format: EventEncoding::from_jsonl_flag(jsonl),
    };
    Ok((launch, turn))
}

/// The database the session lives in, with the temporary directory that
/// holds it when the run is ephemeral.
fn session_database(
    persistence: &PersistenceArgs,
    shared: &SharedArgs,
) -> Result<(PathBuf, Option<tempfile::TempDir>), CliError> {
    if !persistence.ephemeral {
        return Ok((shared.database()?, None));
    }
    let directory = tempfile::tempdir().map_err(|error| {
        io_error(format!(
            "could not create an ephemeral runtime directory: {error}"
        ))
    })?;
    Ok((directory.path().join("ansi.sqlite"), Some(directory)))
}

fn read_instructions(path: &Path) -> Result<String, CliError> {
    std::fs::read_to_string(path).map_err(|error| {
        io_error(format!(
            "could not read instructions {}: {error}",
            path.display()
        ))
    })
}

/// Opens the host on the requested session and returns the prompt header.
pub(super) fn open_host(launch: SessionLaunch) -> Result<(InteractiveHost, TurnHeader), CliError> {
    let SessionLaunch {
        input,
        workspace,
        database,
        ephemeral,
        agent,
        model,
        session,
        name,
        step_budget,
        runtime,
    } = launch;
    let resume = match &session {
        SessionChoice::Resume(query) => Some(query.clone()),
        SessionChoice::Fresh | SessionChoice::Continue => None,
    };
    let socket = runtime_socket(runtime, &workspace, &database)?;
    let config = InteractiveConfig {
        workspace,
        database,
        agent,
        model,
        session: resume,
        name,
        step_budget,
    };
    let host = match &socket {
        Some(socket) => InteractiveHost::attach(config, socket),
        None => InteractiveHost::open(config),
    };
    let mut host = host.map_err(session_backend_error)?;
    if let SessionChoice::Continue = session {
        let resumed = host.resume_latest().map_err(session_backend_error)?;
        if resumed.is_none() {
            return Err(usage_error(
                "no sessions exist in this workspace yet; run ansi without --continue to start one",
            ));
        }
    }
    host.set_input_evidence(input);
    let header = turn_header(&host);
    Ok((host.keep(ephemeral), header))
}

/// Finds or starts the runtime socket; ephemeral runs own their runtime.
fn runtime_socket(
    runtime: RuntimeChoice,
    workspace: &Path,
    database: &Path,
) -> Result<Option<PathBuf>, CliError> {
    match runtime {
        RuntimeChoice::Ephemeral => Ok(None),
        RuntimeChoice::Automatic => {
            if let Some(socket) =
                ansi_frontend::served_socket(database).map_err(session_backend_error)?
            {
                return Ok(Some(socket));
            }
            Ok(Some(
                ansi_frontend::ensure_runtime(workspace, database)
                    .map_err(session_backend_error)?,
            ))
        }
    }
}

/// The header above a turn: only what differs from the defaults.
fn turn_header(host: &InteractiveHost) -> TurnHeader {
    let session = (host.session_display_name() != host.session_name())
        .then(|| host.session_display_name().to_owned());
    let agent = if host.agent_slug() == ansi_frontend::INTERACTIVE_AGENT {
        None
    } else {
        Some(host.agent_slug().to_owned())
    };
    let backend = if host.backend_description() == "local" {
        None
    } else {
        Some(host.backend_description().to_owned())
    };
    TurnHeader {
        workspace: host.workspace().display().to_string(),
        session,
        model: host.model_name(),
        agent,
        backend,
    }
}

fn run_one_shot(
    backend: &mut dyn SessionHost,
    output: &mut CliOutput,
    prompt: String,
) -> Result<u8, CliError> {
    let turn = backend.next_turn();
    let action = submit_interpreter_request(
        backend,
        InterpreterRequest::Text(prompt),
        Some(turn),
        turn,
        output,
        None,
    )?;
    Ok(exit_code(action.completion))
}

struct PromptInput {
    prompt: Option<String>,
    evidence: Option<String>,
}

fn resolve_prompt_input(
    prompt: Option<String>,
    terminal: bool,
    read: impl FnOnce() -> io::Result<String>,
) -> Result<PromptInput, CliError> {
    if terminal {
        if prompt.as_deref() == Some("-") {
            return Err(usage_error("prompt `-` requires redirected stdin"));
        }
        return Ok(PromptInput {
            prompt,
            evidence: None,
        });
    }
    let input = read()?;
    match prompt.as_deref() {
        Some("-") | None => {
            if input.trim().is_empty() {
                return Err(usage_error("stdin is empty; provide a prompt"));
            }
            Ok(PromptInput {
                prompt: Some(input),
                evidence: None,
            })
        }
        Some(_prompt) => Ok(PromptInput {
            prompt,
            evidence: if input.is_empty() { None } else { Some(input) },
        }),
    }
}

/// The exit code of a turn the runtime could not finish for the person.
pub(super) const EXIT_BLOCKED: u8 = 3;
/// The exit code of a turn a signal interrupted, when the signal is unknown.
pub(super) const EXIT_INTERRUPTED: u8 = 130;

/// The process exit code for how a turn ended.
pub(super) const fn exit_code(outcome: TurnOutcome) -> u8 {
    match outcome {
        TurnOutcome::Succeeded => 0,
        TurnOutcome::Failed => 1,
        TurnOutcome::Blocked => EXIT_BLOCKED,
        TurnOutcome::Cancelled => EXIT_INTERRUPTED,
    }
}

pub(super) fn interruption_exit_code(received: &AtomicUsize) -> u8 {
    match received.load(Ordering::SeqCst) {
        0 => EXIT_INTERRUPTED,
        signal => u8::try_from(128 + signal).unwrap_or(EXIT_INTERRUPTED),
    }
}

pub(super) struct CancellationSignal {
    registrations: Vec<signal_hook::SigId>,
}

/// Which signals cancel the turn.
#[derive(Clone, Copy)]
pub(super) enum Signals {
    /// Ctrl-C at a person's terminal.
    Interrupt,
    /// Ctrl-C and the SIGTERM an integrated shell or a runtime sends.
    InterruptAndTerminate,
}

impl CancellationSignal {
    pub(super) fn register(
        cancelled: Arc<AtomicBool>,
        received: Arc<AtomicUsize>,
        signals: Signals,
    ) -> io::Result<Self> {
        let mut registration = Self {
            registrations: Vec::new(),
        };
        let signals = match signals {
            Signals::Interrupt => vec![signal_hook::consts::SIGINT],
            Signals::InterruptAndTerminate => {
                vec![signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM]
            }
        };
        for signal in signals {
            registration
                .registrations
                .push(signal_hook::flag::register_usize(
                    signal,
                    Arc::clone(&received),
                    signal as usize,
                )?);
            registration
                .registrations
                .push(signal_hook::flag::register(signal, Arc::clone(&cancelled))?);
        }
        Ok(registration)
    }
}

impl Drop for CancellationSignal {
    fn drop(&mut self) {
        for registration in &self.registrations {
            signal_hook::low_level::unregister(*registration);
        }
    }
}

pub(super) fn require_workspace_directory(workspace: &std::path::Path) -> Result<(), CliError> {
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

/// Resolves an existing session without choosing or changing its environment.
pub(super) fn attachment_database(
    explicit: Option<PathBuf>,
    selector: &str,
) -> Result<PathBuf, CliError> {
    if explicit.is_some() || env::var_os("ANSI_SESSION_STORE").is_some() {
        return super::args::database_path(explicit);
    }
    let default = super::args::database_path(None)?;
    let mut candidates = vec![default.clone()];
    if let Some(parent) = default.parent() {
        candidates.push(parent.join("vm.sqlite"));
    }
    let mut found = None;
    for database in candidates {
        if !database.exists() {
            continue;
        }
        let dispatch =
            ansi_dispatch::Dispatch::open_read_only(&database).map_err(session_backend_error)?;
        let projection = ansi_frontend::projection::Projection::new(&dispatch);
        let names = projection.session_names().map_err(session_backend_error)?;
        let sessions = projection.first_turns().map_err(session_backend_error)?;
        let candidates = sessions
            .keys()
            .map(|id| (id.as_str(), names.get(id).map(String::as_str)));
        match ansi_frontend::select_session(candidates, selector) {
            Selection::None => continue,
            Selection::Ambiguous => {
                return Err(usage_error(format!(
                    "session {} is ambiguous",
                    selector.trim()
                )));
            }
            Selection::Unique(_) if found.is_some() => {
                return Err(usage_error(
                    "session selector matches multiple journals; pass --session-store PATH",
                ));
            }
            Selection::Unique(_) => found = Some(database.clone()),
        }
    }
    found.ok_or_else(|| {
        usage_error(
            "session not found; use its session ID and --session-store PATH for a custom journal",
        )
    })
}

pub(super) fn send(
    shared: SharedArgs,
    session: &str,
    text: String,
    steer: bool,
) -> Result<u8, CliError> {
    let selector = session.trim();
    let database = attachment_database(shared.session_store.clone(), selector)?;
    let client = ansi_frontend::SessionControlClient::ensure(&shared.workspace()?, &database)
        .map_err(session_backend_error)?;
    let status = client
        .call(&SessionRequest::Show {
            id: selector.to_owned(),
        })
        .map_err(session_backend_error)?;
    let session_id = status["id"]
        .as_str()
        .ok_or_else(|| session_backend_error("the runtime's session reply has no id"))?
        .to_owned();
    if steer {
        client
            .root()
            .call(
                "journal/publish",
                &serde_json::json!({
                    "type": "session.message",
                    "source": "cli",
                    "session_id": session_id,
                    "delivery": "steer",
                    "payload": {"text": text},
                }),
            )
            .map_err(session_backend_error)?;
    } else {
        client
            .call(&SessionRequest::Send(
                ansi_frontend::session_request::Message {
                    id: session_id.clone(),
                    text,
                    ..Default::default()
                },
            ))
            .map_err(session_backend_error)?;
    }
    println!("{session_id}");
    Ok(0)
}

pub(super) fn wait(
    shared: SharedArgs,
    session: &str,
    format: EventEncoding,
) -> Result<u8, CliError> {
    let selector = session.trim();
    let database = attachment_database(shared.session_store.clone(), selector)?;
    let shared = SharedArgs {
        workspace: shared.workspace,
        session_store: Some(database),
    };
    super::delegation::run_session_attachment(shared, selector, format)
}

#[cfg(test)]
mod tests;
