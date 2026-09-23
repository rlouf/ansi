//! Runs one prompt in the foreground: resolves the command line into a
//! launch, opens the host on the right session and runtime, and renders
//! the turn.

use std::env;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::args::{CliSessionArgs, PersistenceArgs, SharedArgs};
use super::delegation::configure_questions;
use super::output::{CliOutput, EventEncoding, submit_interpreter_request};
use super::session_control::SessionControlClient;
use super::{CliError, io_error, session_backend_error, usage_error};
use crate::host::SessionRequest;
use crate::host::{
    InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext, Selection,
};
use crate::interpreter::{InterpreterRequest, SessionHost, StepBudget, TurnOutcome};
use crate::ui::DetailHint;
use crate::ui::terminal::{TurnHeader, background_process, read_prompt_input, runs_as_filter};

pub(super) enum SessionChoice {
    Fresh,
    Continue,
    Resume(String),
}

impl PersistenceArgs {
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
    pub(super) invocation: Option<InvocationContext>,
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

/// Who invoked this run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Caller {
    /// A person at a plain terminal, or a script.
    Terminal,
    /// The integrated zsh, which binds the session and may send SIGTERM.
    IntegratedShell,
}

/// Where the session's turns run.
pub(super) enum RuntimeChoice {
    /// Attach to a server when one serves the database, else run locally.
    Automatic,
    /// Run in this process with a temporary database.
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
pub(super) fn run_session(args: CliSessionArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let caller = if args.shell_session.is_some() {
        Caller::IntegratedShell
    } else {
        Caller::Terminal
    };
    let shell_history_notice = args.shell_history_notice.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let signals = match caller {
        Caller::IntegratedShell => Signals::InterruptAndTerminate,
        Caller::Terminal => Signals::Interrupt,
    };
    let input_signal =
        CancellationSignal::register(Arc::clone(&cancelled), Arc::clone(&received), signals)?;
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
    let interactive = caller == Caller::Terminal
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && match format {
            EventEncoding::Rendered => true,
            EventEncoding::JsonLines => false,
        }
        && turn.prompt.is_none();
    let prompt = turn.prompt;
    let persistent = launch.ephemeral.is_none();
    let database = launch.database.clone();
    let (mut backend, header) = open_host(launch)?;
    if caller == Caller::IntegratedShell {
        attach_shell_services(&mut backend, &database, shell_history_notice.as_deref())?;
    }
    let _signal =
        CancellationSignal::register(backend.cancellation_flag(), Arc::clone(&received), signals)?;
    drop(input_signal);
    if cancelled.load(Ordering::SeqCst) {
        return Ok(interruption_exit_code(&received));
    }
    let hint = if persistent {
        DetailHint::SessionsShow {
            session: backend.session_name().to_owned(),
        }
    } else {
        DetailHint::Omitted
    };
    let next_turn = backend.next_turn();
    let mut output = match caller {
        Caller::IntegratedShell => CliOutput::shell(next_turn, format),
        Caller::Terminal => {
            if interactive {
                CliOutput::new(next_turn, format, hint)
            } else {
                CliOutput::one_shot(next_turn, format)
            }
        }
    };
    if let Some(notice) = shell_history_notice {
        std::fs::File::create(notice)?;
    }
    if interactive {
        let frontend = backend.frontend_id().to_owned();
        let journal = backend.observer_journal().map_err(session_backend_error)?;
        super::repl::run_interactive(
            &mut backend,
            header.to_string(),
            &mut output,
            prompt,
            &received,
            Some((journal, &frontend)),
        )?;
        output.finish()?;
        return Ok(0);
    }
    let prompt =
        prompt.ok_or_else(|| usage_error("provide a quoted prompt or run ansi in a terminal"))?;
    let exit_code = run_one_shot(&mut backend, &mut output, prompt, caller)?;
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
    if env::var_os("ANSI_AGENT_EXECUTION").is_some() && env::var_os("ANSI_EXECUTOR_LEASE").is_none()
    {
        return Err(usage_error(
            "model delegation requires an active executor lease",
        ));
    }
    let CliSessionArgs {
        prompt,
        max_steps,
        agent,
        model,
        instructions,
        persistence,
        jsonl,
        shell_session,
        shell_workspace,
        shell_history_notice: _shell_history_notice,
    } = args;
    if persistence.ephemeral && shared.session_store.is_some() {
        return Err(usage_error("--ephemeral conflicts with --session-store"));
    }
    if let Some(workspace) = &shared.workspace {
        require_workspace_directory(workspace)?;
    }
    let invocation = shell_invocation(
        shell_session.as_deref(),
        shell_workspace.as_deref(),
        prompt.as_deref(),
        &persistence,
    )?;
    let PromptInput {
        prompt,
        evidence: input,
    } = resolve_prompt_input(prompt, io::stdin().is_terminal(), || {
        read_prompt_input(&mut io::stdin().lock(), cancelled)
    })?;
    let (database, ephemeral) = session_database(&persistence, &shared)?;
    let session = match shell_session {
        Some(session) => SessionChoice::Resume(session),
        None => persistence.request(),
    };
    let instructions = match instructions {
        Some(path) => Some(read_instructions(&path)?),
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
    let runtime = persistence.runtime();
    let launch = SessionLaunch {
        input,
        invocation,
        workspace: shell_workspace
            .or(shared.workspace)
            .unwrap_or_else(|| PathBuf::from(".")),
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

/// Decides whether the run is bound to a shell, and how, from the hidden
/// `--shell-*` options and the environment an integrated shell sets.
fn shell_invocation(
    shell_session: Option<&str>,
    shell_workspace: Option<&Path>,
    prompt: Option<&str>,
    persistence: &PersistenceArgs,
) -> Result<Option<InvocationContext>, CliError> {
    match (shell_session, shell_workspace) {
        (Some(session), Some(_workspace)) => {
            if env::var("ANSI_SESSION").ok().as_deref() != Some(session) {
                return Err(usage_error("shell session does not match ANSI_SESSION"));
            }
            if prompt.is_none() {
                return Err(usage_error("provide a quoted prompt: ansi 'prompt'"));
            }
            if persistence.ephemeral
                || persistence.continue_session
                || persistence.resume.is_some()
                || persistence.name.is_some()
            {
                return Err(usage_error(
                    "shell-bound prompts cannot select another session",
                ));
            }
            Ok(Some(InvocationContext::Shell {
                cwd: env::current_dir()?,
                strict_filter: runs_as_filter(),
                external_execution: None,
            }))
        }
        (None, None) => {
            if background_process()
                || env::var_os("ANSI_SESSION").is_some_and(|session| !session.is_empty())
            {
                Ok(Some(InvocationContext::Shell {
                    cwd: env::current_dir()?,
                    strict_filter: runs_as_filter(),
                    external_execution: None,
                }))
            } else {
                Ok(None)
            }
        }
        (Some(_), None) | (None, Some(_)) => Err(usage_error(
            "shell binding requires both a session and workspace",
        )),
    }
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

/// Lets a served runtime ask the person questions and tells it where the
/// shell wants its history notice, when a runtime is serving.
fn attach_shell_services(
    backend: &mut InteractiveHost,
    database: &Path,
    history_notice: Option<&Path>,
) -> Result<(), CliError> {
    let Some(socket) = served_socket(database)? else {
        return Ok(());
    };
    configure_questions(backend, &socket)?;
    if let Some(notice) = history_notice {
        SessionControlClient::connect(&socket)?.call(&SessionRequest::HistoryNotice {
            id: backend.session_name().to_owned(),
            path: notice.to_string_lossy().into_owned(),
        })?;
    }
    Ok(())
}

/// Opens the host on the requested session and returns the prompt header.
pub(super) fn open_host(launch: SessionLaunch) -> Result<(InteractiveHost, TurnHeader), CliError> {
    let SessionLaunch {
        input,
        invocation,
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
    let socket = runtime_socket(runtime, invocation.as_ref(), &workspace, &database)?;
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
    match invocation {
        Some(context) => host
            .configure_invocation(context, input)
            .map_err(session_backend_error)?,
        None => host.set_input_evidence(input),
    }
    let header = turn_header(&host);
    Ok((host.keep(ephemeral), header))
}

/// Finds or starts the runtime socket; ephemeral runs own their runtime.
fn runtime_socket(
    runtime: RuntimeChoice,
    _invocation: Option<&InvocationContext>,
    workspace: &Path,
    database: &Path,
) -> Result<Option<PathBuf>, CliError> {
    match runtime {
        RuntimeChoice::Ephemeral => Ok(None),
        RuntimeChoice::Automatic => {
            if let Some(socket) = served_socket(database)? {
                return Ok(Some(socket));
            }
            Ok(Some(super::serve::ensure_runtime(workspace, database)?))
        }
    }
}

/// The header above a turn: only what differs from the defaults.
fn turn_header(host: &InteractiveHost) -> TurnHeader {
    let agent = if host.agent_slug() == crate::host::INTERACTIVE_AGENT {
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
        model: host.model_name(),
        agent,
        backend,
    }
}

/// Returns the server socket when a server serves this database.
pub(super) fn served_socket(database: &std::path::Path) -> Result<Option<PathBuf>, CliError> {
    let paths = crate::host::runtime_services::RuntimePaths::for_database(database)?;
    let held = super::serve::lease_is_held(&paths).map_err(io_error)?;
    if !held {
        return Ok(None);
    }
    let metadata =
        crate::host::runtime_services::RuntimeMetadata::read(&paths).map_err(io_error)?;
    if metadata
        .as_ref()
        .is_some_and(|metadata| !metadata.vm_execution)
    {
        return Err(session_backend_error(
            "the running runtime predates VM-only execution; run ansi restart",
        ));
    }
    Ok(metadata
        .map(|metadata| metadata.socket)
        .filter(|socket| socket.exists()))
}

fn run_one_shot(
    backend: &mut dyn SessionHost,
    output: &mut CliOutput,
    prompt: String,
    caller: Caller,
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
    let exit_code = if caller == Caller::IntegratedShell && action.action.is_err() {
        1
    } else {
        exit_code(action.completion)
    };
    Ok(exit_code)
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
        return super::paths::database_path(explicit);
    }
    let default = super::paths::database_path(None)?;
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
        let projection = crate::host::projection::Projection::new(&dispatch);
        let names = projection.session_names().map_err(session_backend_error)?;
        let sessions = projection.first_turns().map_err(session_backend_error)?;
        let candidates = sessions
            .keys()
            .map(|id| (id.as_str(), names.get(id).map(String::as_str)));
        match crate::host::select_session(candidates, selector) {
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

/// Connects to the runtime that serves `session`, starting one when none
/// does, and returns the session's host, its database, and the control
/// client that reached it.
fn connect_control(
    shared: &SharedArgs,
    session: &str,
) -> Result<
    (
        InteractiveHost,
        PathBuf,
        super::session_control::SessionControlClient,
    ),
    CliError,
> {
    let database = attachment_database(shared.session_store.clone(), session)?;
    let client =
        super::session_control::SessionControlClient::ensure(&shared.workspace()?, &database)?;
    let host = InteractiveHost::connect_session(client.socket(), session)
        .map_err(session_backend_error)?;
    Ok((host, database, client))
}

pub(super) fn send(shared: SharedArgs, session: &str, text: String) -> Result<u8, CliError> {
    let (host, _database, client) = connect_control(&shared, session)?;
    client.call(&SessionRequest::Send(
        crate::host::session_request::Message {
            id: host.session_name().to_owned(),
            text,
            ..Default::default()
        },
    ))?;
    println!("{}", host.session_name());
    Ok(0)
}

pub(super) fn wait(
    shared: SharedArgs,
    session: &str,
    format: EventEncoding,
) -> Result<u8, CliError> {
    let (host, database, _client) = connect_control(&shared, session)?;
    let shared = SharedArgs {
        workspace: shared.workspace,
        session_store: Some(database),
    };
    super::delegation::run_session_attachment(shared, host.session_name(), format)
}

#[cfg(test)]
mod tests {
    use super::resolve_prompt_input;

    #[test]
    fn bare_terminal_invocation_starts_fresh_without_a_turn() {
        use clap::Parser;

        let cli = crate::cli::args::Cli::try_parse_from(["ansi"]).unwrap();
        match cli.session.persistence.request() {
            super::SessionChoice::Fresh => {}
            super::SessionChoice::Continue | super::SessionChoice::Resume(_) => {
                panic!("bare ansi must start a fresh session")
            }
        }
        let input = resolve_prompt_input(cli.session.prompt, true, || {
            panic!("terminal stdin must remain available to the REPL")
        })
        .unwrap();
        assert_eq!(input.prompt, None);
        assert_eq!(input.evidence, None);
    }

    #[test]
    fn terminal_prompt_does_not_read_stdin() {
        let input = resolve_prompt_input(Some(String::from("review this")), true, || {
            panic!("terminal stdin must not be collected")
        })
        .unwrap();
        assert_eq!(input.prompt.as_deref(), Some("review this"));
        assert_eq!(input.evidence, None);
    }

    #[test]
    fn explicit_instruction_and_pipe_evidence_stay_separate() {
        let input = resolve_prompt_input(Some(String::from("review this")), false, || {
            Ok(String::from("first line\n第二行\n"))
        })
        .unwrap();
        assert_eq!(input.prompt.as_deref(), Some("review this"));
        assert_eq!(input.evidence.as_deref(), Some("first line\n第二行\n"));
    }

    #[test]
    fn explicit_instruction_accepts_empty_redirected_input() {
        let input =
            resolve_prompt_input(Some(String::from("hello")), false, || Ok(String::new())).unwrap();
        assert_eq!(input.prompt.as_deref(), Some("hello"));
        assert_eq!(input.evidence, None);
    }

    #[test]
    fn stdin_prompt_requires_nonempty_redirected_input() {
        assert!(resolve_prompt_input(None, false, || Ok(String::new())).is_err());
        assert!(
            resolve_prompt_input(Some(String::from("-")), false, || {
                Ok(String::from(" \n"))
            })
            .is_err()
        );
        assert!(
            resolve_prompt_input(Some(String::from("-")), true, || {
                panic!("terminal stdin must not be collected")
            })
            .is_err()
        );
        let input = resolve_prompt_input(None, false, || Ok(String::from("hello\n"))).unwrap();
        assert_eq!(input.prompt.as_deref(), Some("hello\n"));
        assert_eq!(input.evidence, None);
    }
}
