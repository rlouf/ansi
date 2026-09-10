//! Parses the command line and dispatches to the session runner or a subcommand.

use std::env;
use std::io::{self, IsTerminal, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use clap::{CommandFactory, FromArgMatches};
use clap_complete::Shell;

use super::args::{Cli, CliSessionArgs, Command, PersistenceArgs, SharedArgs};
use super::inspect::{run_agents, run_events, run_queue, run_sessions};
use super::jobs::{
    configure_questions, delegates, job_call, run_delegation, run_job_admin, run_job_attachment,
};
use super::output::{CliOutput, submit_interpreter_request};
use super::plugins::run_plugins;
use super::serve::{run_restart, run_serve, run_status, run_stop};
use super::shell::{run_history, run_init, run_shell_control, shell_turn_lock};
use super::shim::run_plugin_shim;
use super::{CliError, session_backend_error, usage_error};
use crate::host::{InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext};
use crate::interpreter::{InterpreterRequest, SessionHost, StepBudget, TurnOutcome};
use crate::ui::DetailHint;
use crate::ui::terminal::{
    TurnHeader, background_process, print_resume_guidance, print_turn_opening, read_prompt_input,
    runs_as_filter, stderr_is_terminal,
};

/// Runs the `ansi` command line and returns the process exit code.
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
    match env::current_exe() {
        Ok(executable) => crate::host::runtime::configure_job_executable(executable),
        Err(error) => return report_result(Err(error.into())),
    }
    let arguments = env::args_os().collect::<Vec<_>>();
    if let Some(program) = plugin_program(&arguments) {
        let mut argv = Vec::with_capacity(arguments.len().saturating_sub(1));
        for argument in arguments.iter().skip(1) {
            argv.push(argument.to_string_lossy().into_owned());
        }
        return run_plugin_shim(&program, argv);
    }
    let literal_prompt = arguments.iter().any(|argument| argument == "--");
    if let Some(command) = arguments.get(1).and_then(|argument| argument.to_str())
        && command.starts_with("__shell-")
    {
        return report_result(run_shell_control(command, &arguments[2..]));
    }
    let matches = Cli::command().get_matches_from(arguments);
    let cli = Cli::from_arg_matches(&matches).expect("clap matches must decode into the CLI");
    let result = protect_root_command_typos(&cli, literal_prompt).and_then(|()| execute(cli));
    report_result(result)
}

fn report_result(result: Result<u8, CliError>) -> ExitCode {
    let exit_code = match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            let _result = writeln!(io::stderr().lock(), "error: {error}");
            error.exit_code()
        }
    };
    ExitCode::from(exit_code)
}

/// Run under a plugin's name, the binary is that plugin's shim; under its
/// own name it is `ansi`. A shell the broker equipped finds the plugin
/// through a symlink, and a stale symlink in an ordinary terminal reports
/// that plugins are only available inside ansi rather than starting a
/// session by surprise.
fn plugin_program(arguments: &[std::ffi::OsString]) -> Option<String> {
    let program = arguments.first()?;
    let program = std::path::Path::new(program).file_name()?.to_str()?;
    if program == "ansi" || program.starts_with("ansi-") {
        return None;
    }
    Some(program.to_owned())
}

/// A prompt one or two edits away from a command name is almost always a
/// typo; the person can force the literal prompt with `--`.
pub(super) fn protect_root_command_typos(cli: &Cli, literal_prompt: bool) -> Result<(), CliError> {
    if literal_prompt || cli.command.is_some() {
        return Ok(());
    }
    let Some(prompt) = cli.session.prompt.as_deref() else {
        return Ok(());
    };
    let mut suggestion = None;
    let mut best_distance = usize::MAX;
    for command in [
        "init",
        "history",
        "web",
        "completions",
        "serve",
        "status",
        "stop",
        "sessions",
        "agents",
        "events",
        "queue",
        "plugins",
    ] {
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

fn execute(cli: Cli) -> Result<u8, CliError> {
    let Cli {
        shared,
        command,
        session,
    } = cli;
    match command {
        Some(Command::Init(args)) => {
            reject_run_options(&session)?;
            run_init(args, shared)
        }
        Some(Command::History(args)) => {
            reject_run_options(&session)?;
            run_history(args, shared)
        }
        Some(Command::Jobs(args)) => {
            reject_run_options(&session)?;
            run_job_admin(shared, "list", None, None, args.json)
        }
        Some(Command::Show(args)) => {
            reject_run_options(&session)?;
            run_job_admin(shared, "show", Some(args.id), None, args.json)
        }
        Some(Command::Cancel(args)) => {
            reject_run_options(&session)?;
            run_job_admin(shared, "cancel", Some(args.id), None, args.json)
        }
        Some(Command::Attach(args)) | Some(Command::Wait(args)) => {
            reject_run_options(&session)?;
            run_job_attachment(shared, &args.id, args.json)
        }
        Some(Command::Send(args)) => {
            reject_run_options(&session)?;
            run_job_admin(shared, "send", Some(args.id), Some(args.text), false)
        }
        Some(Command::Answer(args)) => {
            reject_run_options(&session)?;
            run_job_admin(shared, "answer", Some(args.id), Some(args.text), false)
        }
        Some(Command::Ask(args)) => {
            reject_run_options(&session)?;
            run_job_admin(shared, "ask", None, Some(args.question), false)
        }
        Some(Command::Completions(args)) => {
            reject_run_options(&session)?;
            if shared.workspace.is_some() || shared.session_store.is_some() {
                return Err(usage_error(
                    "completions does not accept workspace or session-store selection",
                ));
            }
            let completion = completion_script(args.shell);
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
        Some(Command::Serve(args)) => {
            reject_run_options(&session)?;
            run_serve(args, shared)
        }
        Some(Command::Status(args)) => {
            reject_run_options(&session)?;
            run_status(shared, args.json)
        }
        Some(Command::Stop) => {
            reject_run_options(&session)?;
            run_stop(shared)
        }
        Some(Command::Restart) => {
            reject_run_options(&session)?;
            run_restart(shared)
        }
        Some(Command::Sessions(args)) => {
            reject_run_options(&session)?;
            run_sessions(args, shared)
        }
        Some(Command::Plugins(args)) => {
            reject_run_options(&session)?;
            if shared.workspace.is_some() || shared.session_store.is_some() {
                return Err(usage_error(
                    "plugins does not accept workspace or session-store selection",
                ));
            }
            run_plugins(args)
        }
        Some(Command::Agents(args)) => {
            reject_run_options(&session)?;
            run_agents(shared, args.json)
        }
        Some(Command::Events(args)) => {
            reject_run_options(&session)?;
            run_events(args, shared)
        }
        Some(Command::Queue(args)) => {
            reject_run_options(&session)?;
            run_queue(shared, args.json)
        }
        None => {
            if session.persistence.new_session {
                return Err(usage_error(
                    "--new requires the ansi function in an integrated interactive zsh",
                ));
            }
            if delegates(&session) {
                return run_delegation(session, shared);
            }
            let _guard = shell_turn_lock(&session, &shared)?;
            run_session(session, shared)
        }
    }
}

pub(super) fn reject_run_options(args: &CliSessionArgs) -> Result<(), CliError> {
    let persistence = &args.persistence;
    if args.prompt.is_some()
        || persistence.new_session
        || persistence.resume.is_some()
        || persistence.continue_session
        || persistence.ephemeral
        || args.max_steps.is_some()
        || args.jsonl
        || args.agent.is_some()
        || args.model.is_some()
        || args.instructions.is_some()
    {
        return Err(usage_error(
            "session options cannot be used with an administrative command",
        ));
    }
    Ok(())
}

pub(super) fn completion_script(shell: Shell) -> Vec<u8> {
    let mut command = Cli::command();
    let mut completion = Vec::new();
    clap_complete::generate(shell, &mut command, "ansi", &mut completion);
    if shell != Shell::Zsh {
        return completion;
    }
    let completion = String::from_utf8(completion).expect("clap emits UTF-8 completion scripts");
    let completion = completion
        .replace(":job_id -- Job ID or unique prefix:_default", ":job_id -- Job ID or unique prefix:_ansi_job_ids")
        .replace("'::prompt -- Prompt to run; omit for interactive mode:_default' \\\n", "")
        .replacen("$line[2]", "$line[1]", 3)
        .replacen("    case $state in", "    local ansi_completion_database=${_ANSI_DATABASE-}\n    if [[ -n ${opt_args[--session-store]-} ]]; then\n        ansi_completion_database=${(Q)opt_args[--session-store]}\n    fi\n    case $state in", 1)
        .replace("else\n    compdef _ansi ansi\nfi", "elif (( $+functions[compdef] )); then\n    compdef _ansi ansi\nfi");
    let executable = env::current_exe().expect("the CLI executable was resolved at startup");
    let helper = ZSH_JOB_COMPLETION.replace(
        "@EXECUTABLE@",
        &shell_words::quote(&executable.to_string_lossy()),
    );
    completion
        .replacen("#compdef ansi\n", &format!("#compdef ansi\n\n{helper}"), 1)
        .into_bytes()
}

const ZSH_JOB_COMPLETION: &str = include_str!("shell/completion.zsh");

fn render_completion_guidance(shell: Shell) {
    if !stderr_is_terminal() {
        return;
    }
    let guidance = match shell {
        Shell::Bash => {
            "Install with: ansi completions bash > ~/.local/share/bash-completion/completions/ansi"
        }
        Shell::Zsh => "Install with: ansi completions zsh > ~/.zfunc/_ansi",
        Shell::Fish => "Install with: ansi completions fish > ~/.config/fish/completions/ansi.fish",
        Shell::PowerShell => "Install with: ansi completions powershell > ansi.ps1",
        Shell::Elvish => "Install with: ansi completions elvish > ~/.config/elvish/lib/ansi.elv",
        _other => "Install the generated script where your shell loads completions",
    };
    eprintln!("{guidance}");
}

pub(super) enum SessionRequest {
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
pub(super) struct SessionLaunch {
    pub(super) prompt: Option<String>,
    pub(super) input: Option<String>,
    pub(super) invocation: Option<InvocationContext>,
    pub(super) workspace: PathBuf,
    pub(super) database: PathBuf,
    pub(super) ephemeral: Option<tempfile::TempDir>,
    pub(super) agent: InteractiveAgent,
    pub(super) model: Option<ansi_manifest::ModelSpec>,
    pub(super) session: SessionRequest,
    pub(super) name: Option<String>,
    pub(super) step_budget: StepBudget,
    pub(super) jsonl: bool,
    pub(super) runtime: RuntimeChoice,
}

/// Where the session's turns run.
pub(super) enum RuntimeChoice {
    /// Attach to a server when one serves the database, else run locally.
    Automatic,
    /// Run locally; a served database is an error.
    Local,
    /// Attach to this socket.
    Attach(PathBuf),
}

fn run_session(args: CliSessionArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let shell_bound = args.shell_session.is_some();
    let shell_history_notice = args.shell_history_notice.clone();
    let shell_stage = args.shell_stage.clone();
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
    let Some(prompt) = launch.prompt.clone() else {
        return Err(usage_error(
            "provide a quoted prompt: ansi 'prompt'; or load the shell integration with eval \"$(ansi init zsh)\"",
        ));
    };
    let persistent = launch.ephemeral.is_none();
    let database = launch.database.clone();
    let (mut backend, header) = open_host(launch)?;
    if let Some(stage) = shell_stage {
        let submitted = backend.submit_text(prompt).map_err(session_backend_error)?;
        std::fs::write(
            &stage,
            format!(
                "{} {}\n",
                submitted.queue_item_id.as_str(),
                submitted.run_id
            ),
        )?;
        return Ok(0);
    }
    if shell_bound && let Some(socket) = served_socket(&database)? {
        configure_questions(&mut backend, &socket)?;
        if let Some(notice) = &shell_history_notice {
            let client = crate::host::IpcClient::connect(&socket).map_err(session_backend_error)?;
            job_call(
                &client,
                serde_json::json!({"action": "history_notice", "id": backend.session_name(), "path": notice}),
            )?;
        }
    }
    let _signal = CancellationSignal::register(
        backend.cancellation_flag(),
        Arc::clone(&received),
        shell_bound,
    )?;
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
    let mut output = if shell_bound {
        CliOutput::shell(next_turn, jsonl)
    } else {
        CliOutput::new(next_turn, jsonl, hint)
    };
    if let Some(notice) = shell_history_notice {
        std::fs::File::create(notice)?;
    }
    let exit_code = run_one_shot(&mut backend, &header, &mut output, prompt, shell_bound)?;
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
) -> Result<SessionLaunch, CliError> {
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
        shell_stage,
        yolo: _yolo,
    } = args;
    if persistence.ephemeral && shared.session_store.is_some() {
        return Err(usage_error("--ephemeral conflicts with --session-store"));
    }
    if let Some(workspace) = &shared.workspace {
        require_workspace_directory(workspace)?;
    }
    let invocation = match (&shell_session, &shell_workspace) {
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
            Some(InvocationContext::Shell {
                cwd: std::env::current_dir()?,
                strict_filter: runs_as_filter(),
                external_execution: shell_stage
                    .as_ref()
                    .map(|_| super::bridge::execution_policy()),
            })
        }
        (None, None) => {
            if background_process()
                || std::env::var_os("ANSI_SESSION").is_some_and(|session| !session.is_empty())
            {
                Some(InvocationContext::Shell {
                    cwd: std::env::current_dir()?,
                    strict_filter: runs_as_filter(),
                    external_execution: None,
                })
            } else {
                None
            }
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
            None => (super::inspect::database_path(None)?, None),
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
        invocation,
        workspace: shell_workspace
            .or(shared.workspace)
            .unwrap_or_else(|| PathBuf::from(".")),
        database,
        ephemeral,
        agent,
        model: model.map(ansi_manifest::ModelSpec::new),
        session,
        name,
        step_budget,
        jsonl,
        runtime,
    })
}

/// Opens the host on the requested session and returns the prompt header.
pub(super) fn open_host(launch: SessionLaunch) -> Result<(InteractiveHost, TurnHeader), CliError> {
    let SessionLaunch {
        prompt: _prompt,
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
        RuntimeChoice::Automatic => {
            if invocation.as_ref().is_some_and(InvocationContext::is_shell) {
                Some(super::serve::ensure_job_runtime(&workspace, &database)?)
            } else {
                served_socket(&database)?
            }
        }
    };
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
    if let SessionRequest::Continue = session {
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
    let header = TurnHeader {
        workspace: host.workspace().display().to_string(),
        model: host.model_name(),
        agent,
        backend,
    };
    Ok((host.keep(ephemeral), header))
}

/// Returns the server socket when a server serves this database.
pub(super) fn served_socket(database: &std::path::Path) -> Result<Option<PathBuf>, CliError> {
    let paths = crate::host::runtime_services::RuntimePaths::for_database(database)?;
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
    header: &TurnHeader,
    output: &mut CliOutput,
    prompt: String,
    shell_bound: bool,
) -> Result<u8, CliError> {
    let turn = backend.next_turn();
    if output.is_human() {
        print_turn_opening(header, turn, &prompt)?;
    }
    let action = submit_interpreter_request(
        backend,
        InterpreterRequest::Text(prompt),
        Some(turn),
        turn,
        output,
    )?;
    let exit_code = if shell_bound && action.action.is_err() {
        1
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
        print_resume_guidance(backend.session_display_name());
    }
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

pub(super) fn interruption_exit_code(received: &AtomicUsize) -> u8 {
    match received.load(Ordering::SeqCst) {
        0 => 130,
        signal => u8::try_from(128 + signal).unwrap_or(130),
    }
}

pub(super) struct CancellationSignal {
    registrations: Vec<signal_hook::SigId>,
}

impl CancellationSignal {
    pub(super) fn job(cancelled: Arc<AtomicBool>, received: Arc<AtomicUsize>) -> io::Result<Self> {
        let mut registration = Self {
            registrations: Vec::new(),
        };
        for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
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

/// Prevents a local runtime from competing with a server for the same queue.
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

#[cfg(test)]
mod tests {
    use super::resolve_prompt_input;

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
