//! Runs the interactive session and the one-shot prompt.
//!
//! The runner resolves arguments into a launch, opens the host on the
//! selected session, and then either submits one prompt or reads events from
//! the terminal until the person quits.

use std::io::{self, IsTerminal, Read, Write as _};
use std::num::NonZeroUsize;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use nix::poll::{PollFd, PollFlags, poll};

use clap::Args;

use crate::host::{
    InteractiveAgent, InteractiveConfig, InteractiveHost, ShellJobOutcome, ShellJobResult,
};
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
        long_help = "Prompt to run; omit for interactive mode.\n\nA given prompt is the instruction; redirected stdin is collected separately as evidence (up to 1 MiB). Terminal stdin is never collected. Pass `-` or omit the prompt to use redirected stdin as the instruction. Ctrl-C cancels input collection."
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
    #[arg(long, hide = true, requires = "shell_workspace")]
    pub(super) shell_session: Option<String>,
    #[arg(long, hide = true, requires = "shell_session")]
    pub(super) shell_workspace: Option<PathBuf>,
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
    input: Option<String>,
    shell_cwd: Option<PathBuf>,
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
    let shell_bound = args.shell_session.is_some();
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let input_signal =
        CancellationSignal::register(Arc::clone(&cancelled), Arc::clone(&received), shell_bound)?;
    let launch = match resolve_launch(args, shared, &cancelled) {
        Ok(launch) => launch,
        Err(_error) if cancelled.load(Ordering::SeqCst) => {
            return Ok(interruption_exit_code(&received));
        }
        Err(error) => return Err(error),
    };
    if cancelled.load(Ordering::SeqCst) {
        return Ok(interruption_exit_code(&received));
    }
    let jsonl = launch.jsonl;
    let prompt = launch.prompt.clone();
    let persistent = launch.ephemeral.is_none();
    let (mut backend, header) = open_host(launch)?;
    let _signal = CancellationSignal::register(
        backend.cancellation_flag(),
        Arc::clone(&received),
        shell_bound,
    )?;
    drop(input_signal);
    if cancelled.load(Ordering::SeqCst) {
        return Ok(interruption_exit_code(&received));
    }
    let hint = match (&prompt, persistent) {
        (None, _persistent) => DetailHint::ReplShow,
        (Some(_prompt), false) => DetailHint::Omitted,
        (Some(_prompt), true) => DetailHint::SessionsShow {
            session: backend.session_name().to_owned(),
        },
    };
    let mut session = ReplSession::new(header, backend.next_turn());
    let mut output = if shell_bound {
        CliOutput::shell(session.next_turn(), jsonl)
    } else {
        CliOutput::new(session.next_turn(), jsonl, hint)
    };
    let exit_code = match prompt {
        Some(prompt) => run_one_shot(&mut backend, &mut session, &mut output, prompt, shell_bound)?,
        None => {
            run_interactive(&mut backend, &mut session, &mut output)?;
            0
        }
    };
    output.finish()?;
    if received.load(Ordering::SeqCst) != 0 {
        return Ok(interruption_exit_code(&received));
    }
    Ok(exit_code)
}

fn resolve_launch(
    args: CliSessionArgs,
    shared: SharedArgs,
    cancelled: &AtomicBool,
) -> Result<SessionLaunch, CliError> {
    let CliSessionArgs {
        prompt,
        max_steps,
        agent,
        instructions,
        persistence,
        jsonl,
        shell_session,
        shell_workspace,
    } = args;
    if persistence.ephemeral && shared.session_store.is_some() {
        return Err(usage_error("--ephemeral conflicts with --session-store"));
    }
    if let Some(workspace) = &shared.workspace {
        require_workspace_directory(workspace)?;
    }
    if std::env::var_os("ANSI_AGENT_EXECUTION").as_deref() == Some(std::ffi::OsStr::new("1")) {
        return Err(usage_error("agent delegation is not supported in v0"));
    }
    let shell_cwd = match (&shell_session, &shell_workspace) {
        (Some(session), Some(_workspace)) => {
            if std::env::var("ANSI_SESSION").ok().as_deref() != Some(session) {
                return Err(usage_error("shell session does not match ANSI_SESSION"));
            }
            if prompt.is_none() {
                return Err(usage_error("provide a quoted prompt: ansi 'prompt'"));
            }
            if persistence.ephemeral
                || persistence.continue_session
                || persistence.resume.is_some()
                || persistence.name.is_some()
                || persistence.choose
            {
                return Err(usage_error(
                    "shell-bound prompts cannot select another session",
                ));
            }
            Some(std::env::current_dir()?)
        }
        (None, None) => {
            if let Some(session) = std::env::var_os("ANSI_SESSION")
                && !session.is_empty()
            {
                return Err(usage_error(
                    "agent delegation is not supported in v0; unset ANSI_SESSION to start independently",
                ));
            }
            None
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(usage_error(
                "shell binding requires both a session and workspace",
            ));
        }
    };
    let input = resolve_prompt_input(prompt, io::stdin().is_terminal(), || {
        read_prompt_input(&mut io::stdin().lock(), cancelled)
    })?;
    let PromptInput {
        prompt,
        evidence: input,
    } = input;
    let mut session = match shell_session {
        Some(session) => SessionRequest::Resume(session),
        None => persistence.request(),
    };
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
        input,
        shell_cwd,
        workspace: shell_workspace
            .or(shared.workspace)
            .unwrap_or_else(|| PathBuf::from(".")),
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
        input,
        shell_cwd,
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
    match shell_cwd {
        Some(cwd) => host
            .configure_shell(cwd, input)
            .map_err(session_backend_error)?,
        None => host.set_input_evidence(input),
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
pub(super) fn served_socket(database: &std::path::Path) -> Result<Option<PathBuf>, CliError> {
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
    backend: &mut InteractiveHost,
    session: &mut ReplSession,
    output: &mut CliOutput,
    prompt: String,
    shell_bound: bool,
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
    let exit_code = if shell_bound {
        if action.action.is_err() {
            1
        } else {
            shell_job_exit_code(backend.last_shell_job_result(), action.completion)?
        }
    } else {
        match action.completion {
            TurnOutcome::Succeeded => 0,
            TurnOutcome::Failed => 1,
            TurnOutcome::Blocked => 3,
            TurnOutcome::Cancelled => 130,
        }
    };
    output.finish()?;
    if output.is_human() {
        render_resume_guidance(backend.session_display_name());
    }
    Ok(exit_code)
}

fn shell_job_exit_code(
    result: Option<&ShellJobResult>,
    completion: TurnOutcome,
) -> Result<u8, CliError> {
    let Some(result) = result else {
        return Err(session_backend_error(
            "shell turn finished without completion metadata",
        ));
    };
    let exit_code = match result.outcome {
        ShellJobOutcome::Completed => match completion {
            TurnOutcome::Succeeded => 0,
            TurnOutcome::Failed => 1,
            TurnOutcome::Blocked => 3,
            TurnOutcome::Cancelled => 130,
        },
        ShellJobOutcome::Failed => 1,
        ShellJobOutcome::Blocked => 3,
        ShellJobOutcome::Cancelled => 130,
    };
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
                if let Ok(InterpreterOutcome::SessionChanged(_name)) = &action.action {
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

const MAX_STDIN_BYTES: usize = 1024 * 1024;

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

fn read_prompt_input(
    reader: &mut (impl Read + AsFd),
    cancelled: &AtomicBool,
) -> io::Result<String> {
    let mut input = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "input collection cancelled",
            ));
        }
        let mut descriptors = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
        match poll(&mut descriptors, 50_u16) {
            Ok(0) => continue,
            Ok(_ready) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
        }
        let length = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if input.len().saturating_add(length) > MAX_STDIN_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stdin exceeds the 1 MiB input limit",
            ));
        }
        input.extend_from_slice(&buffer[..length]);
    }
    String::from_utf8(input).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn interruption_exit_code(received: &AtomicUsize) -> u8 {
    match received.load(Ordering::SeqCst) {
        0 => 130,
        signal => u8::try_from(128 + signal).unwrap_or(130),
    }
}

struct CancellationSignal {
    registrations: Vec<signal_hook::SigId>,
}

impl CancellationSignal {
    fn register(
        cancelled: Arc<AtomicBool>,
        received: Arc<AtomicUsize>,
        shell_bound: bool,
    ) -> io::Result<Self> {
        let mut registration = Self {
            registrations: Vec::new(),
        };
        let mut signals = vec![signal_hook::consts::SIGINT];
        if shell_bound {
            signals.push(signal_hook::consts::SIGHUP);
            signals.push(signal_hook::consts::SIGTERM);
        }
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

#[cfg(test)]
mod tests {
    use std::io::{self, Write as _};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{MAX_STDIN_BYTES, read_prompt_input, resolve_prompt_input};

    #[test]
    fn shell_client_status_requires_explicit_job_completion() {
        use crate::host::{ShellJobOutcome, ShellJobResult};
        use crate::interpreter::TurnOutcome;

        for (outcome, expected) in [
            (ShellJobOutcome::Completed, 0),
            (ShellJobOutcome::Failed, 1),
            (ShellJobOutcome::Blocked, 3),
            (ShellJobOutcome::Cancelled, 130),
        ] {
            let result = ShellJobResult {
                outcome,
                result: String::from("Recorded outcome."),
                output: String::new(),
                artifacts: Vec::new(),
                verification: Vec::new(),
            };
            assert_eq!(
                super::shell_job_exit_code(Some(&result), TurnOutcome::Succeeded).unwrap(),
                expected
            );
        }
        assert!(super::shell_job_exit_code(None, TurnOutcome::Succeeded).is_err());
        let result = ShellJobResult {
            outcome: ShellJobOutcome::Completed,
            result: String::from("Claimed completed."),
            output: String::new(),
            artifacts: Vec::new(),
            verification: Vec::new(),
        };
        assert_eq!(
            super::shell_job_exit_code(Some(&result), TurnOutcome::Failed).unwrap(),
            1
        );
        assert_eq!(
            super::shell_job_exit_code(Some(&result), TurnOutcome::Blocked).unwrap(),
            3
        );
        assert_eq!(
            super::shell_job_exit_code(Some(&result), TurnOutcome::Cancelled).unwrap(),
            130
        );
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

    #[test]
    fn bounded_input_keeps_complete_unicode_and_rejects_excess() {
        let input = "é".repeat(MAX_STDIN_BYTES / 2);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(input.as_bytes()).unwrap();
        std::io::Seek::rewind(&mut file).unwrap();
        let cancelled = AtomicBool::new(false);
        assert_eq!(read_prompt_input(&mut file, &cancelled).unwrap(), input);
        file.write_all(b"x").unwrap();
        std::io::Seek::rewind(&mut file).unwrap();
        assert_eq!(
            read_prompt_input(&mut file, &cancelled).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn open_input_pipe_can_be_cancelled_before_eof() {
        let (mut reader, _writer) = UnixStream::pair().unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation = Arc::clone(&cancelled);
        let worker = std::thread::spawn(move || read_prompt_input(&mut reader, &cancellation));
        std::thread::sleep(Duration::from_millis(80));
        cancelled.store(true, Ordering::SeqCst);
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }
}
