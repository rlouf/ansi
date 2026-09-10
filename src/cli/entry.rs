//! Parses the command line and dispatches to the session runner or a subcommand.

use std::env;
use std::io::{self, IsTerminal, Read, Write as _};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use nix::poll::{PollFd, PollFlags, poll};

use clap::{CommandFactory, FromArgMatches};
use clap_complete::Shell;

use super::args::{
    Cli, CliSessionArgs, Command, HistoryArgs, InitArgs, PersistenceArgs, SharedArgs,
};
use super::inspect::{run_agents, run_events, run_queue, run_sessions};
use super::output::{CliOutput, submit_interpreter_request};
use super::plugins::run_plugins;
use super::serve::{run_restart, run_serve, run_status, run_stop};
use super::shim::run_plugin_shim;
use super::{CliError, session_backend_error, usage_error};
use crate::host::{
    Backend, InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext, Projection,
    ShellCommandRecord, shell_binding_event, shell_command_event,
};
use crate::interpreter::{InterpreterRequest, SessionHost, StepBudget, TurnOutcome};
use crate::ui::DetailHint;
use ansi_dispatch::Dispatch;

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
fn protect_root_command_typos(cli: &Cli, literal_prompt: bool) -> Result<(), CliError> {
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

fn reject_run_options(args: &CliSessionArgs) -> Result<(), CliError> {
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

fn completion_script(shell: Shell) -> Vec<u8> {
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
        .replacen("#compdef ansi\n", &format!("#compdef ansi\n{helper}"), 1)
        .into_bytes()
}

const ZSH_JOB_COMPLETION: &str = r#"
_ansi_job_ids() {
  local executable=@EXECUTABLE@
  [[ -n ${_ANSI_EXE-} ]] && executable=$_ANSI_EXE
  local id description
  local -a ids descriptions
  while IFS= read -r -d '' id && IFS= read -r -d '' description; do
    ids+=( "$id" )
    descriptions+=( "$id  $description" )
  done < <(command "$executable" __shell-complete-jobs "${ansi_completion_database-}" 2>/dev/null)
  (( ${#ids} )) && compadd -d descriptions -a ids
}
"#;

fn render_completion_guidance(shell: Shell) {
    if !super::is_human_stderr() {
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

pub(super) fn background_process() -> bool {
    let Ok(terminal) = std::fs::File::open("/dev/tty") else {
        return false;
    };
    nix::unistd::tcgetpgrp(&terminal).is_ok_and(|foreground| foreground != nix::unistd::getpgrp())
}

fn delegates(args: &CliSessionArgs) -> bool {
    args.prompt.is_some()
        && (background_process()
            || env::var_os("ANSI_EXECUTOR_LEASE").is_some()
            || (args.shell_session.is_none()
                && env::var_os("ANSI_SESSION").is_some_and(|value| !value.is_empty())))
}

pub(super) fn job_call(
    client: &crate::host::IpcClient,
    params: serde_json::Value,
) -> Result<serde_json::Value, CliError> {
    let mut params = params
        .as_object()
        .cloned()
        .ok_or_else(|| usage_error("job parameters must be an object"))?;
    if let Ok(lease) = env::var("ANSI_EXECUTOR_LEASE") {
        params.insert("lease".to_owned(), serde_json::Value::String(lease));
    }
    loop {
        let value = client
            .request("ansi.jobs", params.clone())
            .map_err(session_backend_error)?;
        if params["action"] != "wait_off" || value["ready"] != false {
            return Ok(value);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn run_delegation(args: CliSessionArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if env::var_os("ANSI_EXECUTOR_LEASE").is_some()
        && (args.agent.is_some()
            || args.model.is_some()
            || args.instructions.is_some()
            || args.max_steps.is_some())
    {
        return Err(usage_error(
            "model children inherit their parent's pinned agent, model, instructions, and step budget",
        ));
    }
    if env::var_os("ANSI_AGENT_EXECUTION").is_some() && env::var_os("ANSI_EXECUTOR_LEASE").is_none()
    {
        return Err(usage_error(
            "model delegation requires an active executor lease",
        ));
    }
    if args.persistence.ephemeral
        || args.persistence.local
        || args.persistence.resume.is_some()
        || args.persistence.continue_session
        || args.persistence.choose
        || args.persistence.name.is_some()
    {
        return Err(usage_error(
            "delegated jobs use the durable runtime and their own session",
        ));
    }
    let parent = args
        .shell_session
        .clone()
        .or_else(|| env::var("ANSI_SESSION").ok());
    if env::var_os("ANSI_EXECUTOR_LEASE").is_none()
        && let Some(parent) = &parent
    {
        let database = super::inspect::database_path(shared.session_store.clone())?;
        if !database.exists()
            || !Projection::new(&Dispatch::open(&database).map_err(session_backend_error)?)
                .shell_bindings()
                .map_err(session_backend_error)?
                .contains_key(parent)
        {
            return Err(usage_error(
                "inherited lineage does not name a registered shell session",
            ));
        }
    }
    let notice = args.shell_history_notice.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::job(Arc::clone(&cancelled), Arc::clone(&received))?;
    let launch = resolve_launch(args, shared, &cancelled)?;
    let prompt = launch
        .prompt
        .clone()
        .ok_or_else(|| usage_error("a job requires a quoted objective"))?;
    let input = launch.input.clone();
    let database = std::path::absolute(&launch.database)?;
    let workspace = std::fs::canonicalize(&launch.workspace)?;
    let jsonl = launch.jsonl;
    let socket = super::serve::ensure_job_runtime(&workspace, &database)?;
    let client = crate::host::IpcClient::connect(&socket).map_err(session_backend_error)?;
    let parent = match parent {
        Some(parent) => parent,
        None => {
            let parent = format!("shell-{}", uuid::Uuid::new_v4());
            let event =
                shell_binding_event(&parent, &workspace, chrono::Utc::now().timestamp_millis());
            let backend = Backend::attach(&socket, &database).map_err(session_backend_error)?;
            backend.append(event).map_err(session_backend_error)?;
            parent
        }
    };
    let (host, _header) = open_host(launch)?;
    let job = job_call(
        &client,
        serde_json::json!({
            "action": "admit", "key": uuid::Uuid::new_v4().to_string(), "parent": parent,
            "objective": prompt, "stdin": input, "cwd": std::env::current_dir()?,
        "revision_id": host.revision_id(), "agent": host.agent_slug(), "history_notice": notice,
        "strict_filter": strict_filter_input(),
        }),
    )?;
    drop(host);
    let delegated = env::var_os("ANSI_EXECUTOR_LEASE").is_some();
    let id = job["id"].clone();
    if delegated {
        job_call(&client, serde_json::json!({"action": "wait_on", "id": id}))?;
    }
    let result = follow_job_client(&database, &socket, job, jsonl, cancelled, received);
    if delegated {
        let _released = job_call(&client, serde_json::json!({"action": "wait_off", "id": id}));
    }
    result
}

struct QuestionClient {
    client: crate::host::IpcClient,
    owner: String,
    cancellation: Arc<AtomicBool>,
    reader: Option<(
        serde_json::Value,
        std::sync::mpsc::Receiver<io::Result<String>>,
    )>,
    printed: bool,
}

impl QuestionClient {
    fn new(socket: &Path, cancellation: Arc<AtomicBool>) -> Result<Self, CliError> {
        Ok(Self {
            client: crate::host::IpcClient::connect(socket).map_err(session_backend_error)?,
            owner: uuid::Uuid::new_v4().to_string(),
            cancellation,
            reader: None,
            printed: false,
        })
    }

    fn poll(&mut self, session: &str) -> Result<(), crate::interpreter::InterpreterError> {
        let error = |message: String| {
            crate::interpreter::InterpreterError::from(crate::transcript::SessionError::invalid(
                message,
            ))
        };
        if self.cancellation.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Some((question, reader)) = &self.reader {
            if !self.printed && !background_process() {
                let mut terminal = std::fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/tty")
                    .map_err(|cause| error(cause.to_string()))?;
                writeln!(
                    terminal,
                    "\n✦ {}",
                    question["text"].as_str().unwrap_or_default()
                )
                .map_err(|cause| error(cause.to_string()))?;
                terminal.flush().map_err(|cause| error(cause.to_string()))?;
                self.printed = true;
            }
            match reader.try_recv() {
                Ok(answer) => {
                    let answer = answer.map_err(|cause| error(cause.to_string()))?;
                    job_call(&self.client, serde_json::json!({"action": "answer", "id": session,
                        "question_id": question["question_id"], "owner": self.owner, "text": answer}))
                        .map_err(|cause| error(cause.to_string()))?;
                    self.reader = None;
                    self.printed = false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(error("the terminal input reader stopped".to_owned()));
                }
            }
            return Ok(());
        }
        let value = job_call(
            &self.client,
            serde_json::json!({"action": "questions", "id": session}),
        )
        .map_err(|cause| error(cause.to_string()))?;
        let Some(question) = value["questions"]
            .as_array()
            .and_then(|questions| {
                questions
                    .iter()
                    .find(|question| question["answer"].is_null() && question["closed"] != true)
            })
            .cloned()
        else {
            return Ok(());
        };
        if env::var_os("ANSI_EXECUTOR_LEASE").is_some() {
            return Err(error(format!(
                "job-needs-input: {session}: {}. Use ansi answer {session} 'answer', then ansi wait {session}; escalate with ansi ask if needed.",
                question["text"].as_str().unwrap_or_default()
            )));
        }
        let claim = job_call(
            &self.client,
            serde_json::json!({"action": "claim_input", "id": session,
            "question_id": question["question_id"], "owner": self.owner, "pid": std::process::id()}),
        );
        if let Err(cause) = claim {
            if cause.to_string().contains("another live client") {
                return Ok(());
            }
            return Err(error(cause.to_string()));
        }
        let terminal = match std::fs::File::open("/dev/tty") {
            Ok(terminal) => terminal,
            Err(cause) => {
                let _cancelled = self.client.request("session.cancel", serde_json::json!({
                    "session_id": session, "run_id": question["run"], "reason": "no controlling terminal is available for the question",
                }).as_object().unwrap().clone());
                return Err(error(format!(
                    "cannot ask without a controlling terminal: {cause}"
                )));
            }
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("ansi-question".to_owned())
            .spawn(move || {
                use std::io::BufRead as _;
                let mut line = String::new();
                let result = io::BufReader::new(terminal)
                    .read_line(&mut line)
                    .and_then(|count| {
                        if count == 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "terminal input closed",
                            ));
                        }
                        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
                    });
                let _sent = sender.send(result);
            })
            .map_err(|cause| error(cause.to_string()))?;
        self.reader = Some((question, receiver));
        Ok(())
    }
}

fn configure_questions(host: &mut InteractiveHost, socket: &Path) -> Result<(), CliError> {
    let mut questions = QuestionClient::new(socket, host.cancellation_flag())?;
    host.set_question_poll(Box::new(move |session| questions.poll(session)));
    Ok(())
}

fn strict_filter_input() -> bool {
    let Ok(input) = nix::sys::stat::fstat(io::stdin()) else {
        return false;
    };
    let kind = nix::sys::stat::SFlag::from_bits_truncate(
        input.st_mode & nix::sys::stat::SFlag::S_IFMT.bits(),
    );
    !io::stdout().is_terminal()
        && (kind == nix::sys::stat::SFlag::S_IFIFO || kind == nix::sys::stat::SFlag::S_IFREG)
}

fn run_ask(client: &crate::host::IpcClient, question: &str) -> Result<u8, CliError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::job(Arc::clone(&cancelled), Arc::clone(&received))?;
    let question = job_call(
        client,
        serde_json::json!({"action": "ask", "text": question}),
    )?;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Ok(interruption_exit_code(&received));
        }
        let question = job_call(
            client,
            serde_json::json!({"action": "question_show", "question_id": question["question_id"]}),
        )?;
        if let Some(answer) = question["answer"]["text"].as_str()
            && question["ready"] != false
        {
            println!("{answer}");
            return Ok(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn run_job_admin(
    shared: SharedArgs,
    action: &str,
    id: Option<String>,
    text: Option<String>,
    json: bool,
) -> Result<u8, CliError> {
    let database = super::inspect::database_path(shared.session_store)?;
    let workspace = super::inspect::canonical_workspace(shared.workspace.as_deref())?;
    let socket = super::serve::ensure_job_runtime(&workspace, &database)?;
    let client = crate::host::IpcClient::connect(&socket).map_err(session_backend_error)?;
    if action == "ask" {
        return run_ask(
            &client,
            text.as_deref()
                .ok_or_else(|| usage_error("provide a question"))?,
        );
    }
    let value = job_call(
        &client,
        serde_json::json!({"action": action, "id": id, "text": text}),
    )?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(session_backend_error)?
        );
    } else if action == "list" {
        for job in value["jobs"].as_array().into_iter().flatten() {
            println!(
                "{}  {}  {}  {}",
                job["id"].as_str().unwrap_or_default(),
                job["status"].as_str().unwrap_or_default(),
                job["objective"].as_str().unwrap_or_default(),
                job["workspace"]["directory"].as_str().unwrap_or_default()
            );
        }
        for setup in value["setups"].as_array().into_iter().flatten() {
            println!(
                "{}  setup_failed  {}",
                setup["id"].as_str().unwrap_or_default(),
                setup["directory"].as_str().unwrap_or_default()
            );
        }
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(session_backend_error)?
        );
    }
    Ok(0)
}

fn run_job_attachment(shared: SharedArgs, id: &str, json: bool) -> Result<u8, CliError> {
    let database = super::inspect::database_path(shared.session_store)?;
    let workspace = super::inspect::canonical_workspace(shared.workspace.as_deref())?;
    let socket = super::serve::ensure_job_runtime(&workspace, &database)?;
    let client = crate::host::IpcClient::connect(&socket).map_err(session_backend_error)?;
    let job = job_call(&client, serde_json::json!({"action": "show", "id": id}))?;
    let id = job["id"]
        .as_str()
        .ok_or_else(|| usage_error("job response has no stable ID"))?
        .to_owned();
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::job(Arc::clone(&cancelled), Arc::clone(&received))?;
    let delegated = env::var_os("ANSI_EXECUTOR_LEASE").is_some();
    if delegated {
        job_call(&client, serde_json::json!({"action": "wait_on", "id": id}))?;
    }
    let result = follow_job_client(&database, &socket, job, json, cancelled, received);
    if delegated {
        let _released = job_call(&client, serde_json::json!({"action": "wait_off", "id": id}));
    }
    result
}

fn follow_job_client(
    database: &Path,
    socket: &Path,
    job: serde_json::Value,
    json: bool,
    cancelled: Arc<AtomicBool>,
    received: Arc<AtomicUsize>,
) -> Result<u8, CliError> {
    let id = job["id"]
        .as_str()
        .ok_or_else(|| usage_error("the runtime returned no job ID"))?;
    let mut host = InteractiveHost::attach(
        InteractiveConfig {
            model: None,
            workspace: PathBuf::from(
                job["workspace"]["directory"]
                    .as_str()
                    .ok_or_else(|| usage_error("the job has no workspace"))?,
            ),
            database: database.to_path_buf(),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: Some(id.to_owned()),
            name: None,
            step_budget: StepBudget::Unlimited,
        },
        socket,
    )
    .map_err(session_backend_error)?;
    configure_questions(&mut host, socket)?;
    let _signal = CancellationSignal::job(host.cancellation_flag(), Arc::clone(&received))?;
    let client = crate::host::IpcClient::connect(socket).map_err(session_backend_error)?;
    let mut output = CliOutput::job(1, json);
    let mut completion = TurnOutcome::Failed;
    let mut rendering = Ok(());
    let result = host.follow_job(
        &job,
        &mut || {
            let _status = job_call(&client, serde_json::json!({"action": "show", "id": id}))
                .map_err(|error| crate::transcript::SessionError::invalid(error.to_string()))?;
            Ok(())
        },
        &mut |event| {
            if let crate::interpreter::InterpreterEvent::TurnFinished { outcome, .. } = &event {
                completion = *outcome;
            }
            if rendering.is_ok() {
                rendering = output.render(&event);
            }
        },
    );
    output.finish_turn(completion)?;
    output.finish()?;
    rendering?;
    if let Err(error) = result {
        if error.to_string().contains("job-needs-input:") {
            eprintln!("{error}");
            return Ok(3);
        }
        return Err(session_backend_error(error));
    }
    if cancelled.load(Ordering::SeqCst) || received.load(Ordering::SeqCst) != 0 {
        return Ok(interruption_exit_code(&received));
    }
    Ok(match completion {
        TurnOutcome::Succeeded => 0,
        TurnOutcome::Failed => 1,
        TurnOutcome::Blocked => 3,
        TurnOutcome::Cancelled => 130,
    })
}

fn shell_turn_lock(
    args: &CliSessionArgs,
    shared: &SharedArgs,
) -> Result<Option<std::fs::File>, CliError> {
    let Some(session) = args.shell_session.as_deref() else {
        return Ok(None);
    };
    let database = super::inspect::database_path(shared.session_store.clone())?;
    let dispatch = Dispatch::open(&database).map_err(session_backend_error)?;
    if !Projection::new(&dispatch)
        .shell_bindings()
        .map_err(session_backend_error)?
        .contains_key(session)
    {
        return Err(usage_error(
            "shell continuation does not name a registered binding",
        ));
    }
    let key = blake3::hash(session.as_bytes()).to_hex();
    let directory = database.parent().unwrap_or_else(|| Path::new("."));
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(format!("shell-{key}.lock")))?;
    fs2::FileExt::try_lock_exclusive(&lock).map_err(|error| {
        usage_error(format!("shell session is already running a turn: {error}"))
    })?;
    Ok(Some(lock))
}

fn run_init(args: InitArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let executable = env::current_exe()?;
    let workspace = super::inspect::canonical_workspace(shared.workspace.as_deref())?;
    let database = std::path::absolute(super::inspect::database_path(shared.session_store)?)?;
    let selected = args.session.unwrap_or_default();
    let script = ZSH_INTEGRATION
        .replace(
            "@EXECUTABLE@",
            &shell_words::quote(&executable.to_string_lossy()),
        )
        .replace(
            "@DATABASE@",
            &shell_words::quote(&database.to_string_lossy()),
        )
        .replace(
            "@WORKSPACE@",
            &shell_words::quote(&workspace.to_string_lossy()),
        )
        .replace("@SESSION@", &shell_words::quote(&selected));
    let result = io::stdout()
        .write_all(script.as_bytes())
        .and_then(|()| io::stdout().write_all(&completion_script(Shell::Zsh)));
    if let Err(error) = result
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(error.into());
    }
    Ok(0)
}

const JOB_EXECUTOR_SCRIPT: &str = r#"
exec </dev/null 2>&"$ANSI_EXECUTOR_STDERR_FD"
eval "exec ${ANSI_EXECUTOR_STDERR_FD}>&-"
unset ANSI_EXECUTOR_STDERR_FD
set -m
set +H
if [[ -n ${ANSI_EXECUTOR_READY-} ]]; then
  while [[ ! -f $ANSI_EXECUTOR_READY ]]; do sleep 0.01; done
  unset ANSI_EXECUTOR_READY
fi
_ansi_command_finished() {
  local ansi_status=$?
  trap - EXIT
  printf '%s\n' "$ansi_status" > "$ANSI_EXECUTOR_STATUS"
  wait
  exit "$ansi_status"
}
trap _ansi_command_finished EXIT
eval "$1"
"#;

fn shell_records(
    database: &Path,
    session: &str,
    after: u64,
) -> Result<Vec<ShellCommandRecord>, CliError> {
    if !database.exists() {
        return Err(usage_error(
            "runtime database does not exist; initialize a shell first",
        ));
    }
    let dispatch = Dispatch::open(database).map_err(session_backend_error)?;
    Projection::new(&dispatch)
        .shell_commands(session, after)
        .map_err(session_backend_error)
}

fn run_history(args: HistoryArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = super::inspect::database_path(shared.session_store)?;
    if let Some(address) = args.object {
        if !database.exists() {
            return Err(usage_error(
                "runtime database does not exist; initialize a shell first",
            ));
        }
        let dispatch = Dispatch::open(&database).map_err(session_backend_error)?;
        let object = dispatch
            .trace_object(&address)
            .map_err(session_backend_error)?
            .ok_or_else(|| usage_error(format!("no retained history object at {address}")))?;
        if object.schema != "ansi.shell_command.v1" && object.schema != "ansi.shell_output.v1" {
            return Err(usage_error(
                "the object is not a shell command or output record",
            ));
        }
        let mut output = io::stdout().lock();
        serde_json::to_writer_pretty(&mut output, &object).map_err(session_backend_error)?;
        writeln!(output)?;
        return Ok(0);
    }
    let session = args
        .session
        .or_else(|| env::var("ANSI_SESSION").ok())
        .filter(|session| !session.is_empty())
        .ok_or_else(|| usage_error("pass --session or initialize this shell with ansi init zsh"))?;
    let records = shell_records(&database, &session, args.after)?;
    let mut output = io::stdout().lock();
    if args.json {
        serde_json::to_writer_pretty(&mut output, &records).map_err(session_backend_error)?;
        writeln!(output)?;
    } else {
        for record in records {
            writeln!(
                output,
                "{} {} {} [{}] {}\n  {}",
                record.cursor,
                record.actor,
                record.id,
                record
                    .exit_code
                    .map_or_else(|| record.outcome.clone(), |status| status.to_string()),
                record.cwd.display(),
                record.command
            )?;
        }
    }
    Ok(0)
}

fn append_shell_event(database: &Path, event: ansi_journal::Event) -> Result<(), CliError> {
    append_shell_event_within(database, event, std::time::Duration::from_millis(250))
}

fn append_shell_event_within(
    database: &Path,
    event: ansi_journal::Event,
    deadline: std::time::Duration,
) -> Result<(), CliError> {
    if let Some(parent) = database.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(socket) = served_socket(database)? {
        let backend = Backend::attach_with_timeout(&socket, database, deadline)
            .map_err(session_backend_error)?;
        backend.append(event).map_err(session_backend_error)?;
    } else {
        let mut dispatch = Dispatch::open(database).map_err(session_backend_error)?;
        crate::host::append_session_event(&mut dispatch, event).map_err(session_backend_error)?;
    }
    Ok(())
}

fn run_shell_control(command: &str, arguments: &[std::ffi::OsString]) -> Result<u8, CliError> {
    let mut values = Vec::new();
    for argument in arguments {
        values.push(
            argument
                .to_str()
                .ok_or_else(|| usage_error("shell metadata must be UTF-8"))?,
        );
    }
    match (command, values.as_slice()) {
        ("__shell-complete-jobs", [database]) => {
            let database = if database.is_empty() {
                None
            } else {
                Some(PathBuf::from(database))
            };
            let Ok(database) = super::inspect::database_path(database) else {
                return Ok(0);
            };
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _sent = sender.send(super::inspect::job_candidates(&database));
            });
            if let Ok(Ok(candidates)) = receiver.recv_timeout(std::time::Duration::from_millis(150))
            {
                let mut stdout = io::stdout().lock();
                for (id, description) in candidates {
                    write!(stdout, "{id}\0{description}\0")?;
                }
            }
            return Ok(0);
        }
        ("__shell-host", [workspace, database]) => {
            return super::serve::run_job_host(Path::new(workspace), Path::new(database));
        }
        ("__shell-bridge", [database, workspace, session]) => {
            return super::bridge::run_shell_bridge(
                Path::new(database),
                Path::new(workspace),
                session,
            );
        }
        ("__shell-kick", []) => {
            return super::bridge::kick_terminal(b'\r');
        }
        ("__shell-kick", [byte]) => {
            let byte = byte
                .parse::<u8>()
                .map_err(|_error| usage_error("the key must be a byte value"))?;
            return super::bridge::kick_terminal(byte);
        }
        ("__shell-executor", [terminal, completion, source]) => {
            use std::os::fd::AsRawFd as _;
            use std::os::unix::process::CommandExt as _;

            nix::unistd::setsid().map_err(io::Error::from)?;
            let terminal = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(terminal)?;
            rustix::process::ioctl_tiocsctty(&terminal).map_err(io::Error::from)?;
            let stderr = rustix::io::dup(io::stderr()).map_err(io::Error::from)?;
            nix::fcntl::fcntl(
                &stderr,
                nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
            )
            .map_err(io::Error::from)?;
            let error = std::process::Command::new("/bin/bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "-i",
                    "-c",
                    JOB_EXECUTOR_SCRIPT,
                    "ansi-executor",
                    source,
                ])
                .env("ANSI_EXECUTOR_STATUS", completion)
                .env("ANSI_EXECUTOR_STDERR_FD", stderr.as_raw_fd().to_string())
                .stdin(terminal.try_clone()?)
                .stderr(terminal)
                .exec();
            return Err(error.into());
        }
        ("__shell-new", arguments) => {
            let mut argv = vec!["ansi"];
            argv.extend_from_slice(arguments);
            let matches = Cli::command()
                .try_get_matches_from(argv)
                .map_err(|error| usage_error(error.to_string()))?;
            let cli =
                Cli::from_arg_matches(&matches).map_err(|error| usage_error(error.to_string()))?;
            protect_root_command_typos(&cli, arguments.contains(&"--"))?;
            if cli.command.is_some() {
                reject_run_options(&cli.session)?;
            }
            if !cli.session.persistence.new_session || cli.session.shell_session.is_none() {
                return Err(usage_error("session rotation requires an integrated shell"));
            }
            let has_prompt = cli.session.prompt.is_some();
            if !has_prompt
                && (cli.session.max_steps.is_some()
                    || cli.session.agent.is_some()
                    || cli.session.model.is_some()
                    || cli.session.instructions.is_some()
                    || cli.session.jsonl
                    || cli.session.persistence.local
                    || cli.session.persistence.attach.is_some())
            {
                return Err(usage_error("turn options with --new require a prompt"));
            }
            let _guard = shell_turn_lock(&cli.session, &cli.shared)?;
            let database = super::inspect::database_path(cli.shared.session_store)?;
            let workspace = super::inspect::canonical_workspace(cli.shared.workspace.as_deref())?;
            run_shell_control(
                "__shell-bind",
                &[
                    database.into_os_string(),
                    workspace.into_os_string(),
                    std::ffi::OsString::new(),
                ],
            )?;
            println!("ansi_new_prompt={}", u8::from(has_prompt));
        }
        ("__shell-bind", [database, workspace, selected]) => {
            let database = Path::new(database);
            let mut workspace = std::fs::canonicalize(workspace)?;
            let session = if selected.is_empty() {
                format!("session-{}", uuid::Uuid::new_v4().simple())
            } else {
                let dispatch = Dispatch::open(database).map_err(session_backend_error)?;
                let bindings = Projection::new(&dispatch)
                    .shell_bindings()
                    .map_err(session_backend_error)?;
                if let Some(existing) = bindings.get(*selected) {
                    workspace = existing.clone();
                } else {
                    let turns = Projection::new(&dispatch)
                        .first_turns()
                        .map_err(session_backend_error)?;
                    let revision = turns
                        .get(*selected)
                        .and_then(|turn| turn.project_revision())
                        .ok_or_else(|| {
                            usage_error("explicit binding requires an existing full session ID")
                        })?;
                    let revisions = crate::host::ProjectRevisionStore::new(
                        database
                            .parent()
                            .unwrap_or_else(|| Path::new("."))
                            .join("revisions"),
                    );
                    let revision = revisions
                        .load(revision)
                        .map_err(session_backend_error)?
                        .ok_or_else(|| {
                            usage_error("the selected session's project revision is unavailable")
                        })?;
                    workspace = revision.project_root().to_path_buf();
                }
                (*selected).to_owned()
            };
            let event =
                shell_binding_event(&session, &workspace, chrono::Utc::now().timestamp_millis());
            if let Err(error) = append_shell_event(database, event.clone()) {
                // A busy runtime must not cost the person their prompt. The
                // binding is idempotent, so a detached retry lands it later.
                let retry = std::process::Command::new(std::env::current_exe()?)
                    .arg("__shell-bind-retry")
                    .arg(database)
                    .arg(serde_json::to_string(&event).map_err(session_backend_error)?)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
                if retry.is_err() {
                    return Err(error);
                }
            }
            println!(
                "typeset -g _ANSI_SESSION={} _ANSI_WORKSPACE={} _ANSI_BINDING={}",
                shell_words::quote(&session),
                shell_words::quote(&workspace.to_string_lossy()),
                uuid::Uuid::new_v4().simple()
            );
        }
        ("__shell-bind-retry", [database, event]) => {
            let event: ansi_journal::Event =
                serde_json::from_str(event).map_err(|error| usage_error(error.to_string()))?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            loop {
                if append_shell_event_within(
                    Path::new(database),
                    event.clone(),
                    std::time::Duration::from_secs(5),
                )
                .is_ok()
                    || std::time::Instant::now() >= deadline
                {
                    return Ok(0);
                }
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
        ("__shell-lease", [database, workspace, session, pid]) => {
            let pid: u32 = pid
                .parse()
                .map_err(|_error| usage_error("the shell pid must be a number"))?;
            let paths = crate::host::runtime_services::RuntimePaths::for_database(database)?;
            if !super::serve::lease_is_held(&paths).map_err(session_backend_error)? {
                return Ok(3);
            }
            let client =
                crate::host::IpcClient::connect(paths.socket()).map_err(session_backend_error)?;
            let mut params = serde_json::Map::new();
            params.insert(
                "session".to_owned(),
                serde_json::Value::String((*session).to_owned()),
            );
            params.insert("pid".to_owned(), serde_json::Value::from(pid));
            let reply = client
                .request("ansi.plugin.lease", params)
                .map_err(session_backend_error)?;
            let (Some(lease_id), Some(path)) = (reply["lease_id"].as_str(), reply["path"].as_str())
            else {
                return Ok(3);
            };
            let file: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)
                .map_err(|error| session_backend_error(format!("lease file: {error}")))?;
            let (Some(socket), Some(token), Some(bin)) = (
                file["socket"].as_str(),
                file["token"].as_str(),
                file["path"].as_str(),
            ) else {
                return Err(session_backend_error("lease file: missing fields"));
            };
            let _workspace = workspace;
            println!(
                "typeset -gx ANSI_PLUGIN_SOCKET={} ANSI_PLUGIN_TOKEN={}\ntypeset -g _ANSI_LEASE={} _ANSI_PLUGIN_BIN={}\npath=(\"$_ANSI_PLUGIN_BIN\" $path)",
                shell_words::quote(socket),
                shell_words::quote(token),
                shell_words::quote(lease_id),
                shell_words::quote(bin),
            );
            return Ok(0);
        }
        ("__shell-release", [database, lease_id]) => {
            let paths = crate::host::runtime_services::RuntimePaths::for_database(database)?;
            if !super::serve::lease_is_held(&paths).unwrap_or(false) {
                return Ok(0);
            }
            if let Ok(client) = crate::host::IpcClient::connect(paths.socket()) {
                let mut params = serde_json::Map::new();
                params.insert(
                    "lease_id".to_owned(),
                    serde_json::Value::String((*lease_id).to_owned()),
                );
                let _released = client.request("ansi.plugin.release", params);
            }
            return Ok(0);
        }
        ("__shell-record", [database, session, id, cwd, started, status, completed]) => {
            let mut command = String::new();
            io::stdin().take(1_048_577).read_to_string(&mut command)?;
            if command.len() > 1_048_576 || command.contains('\0') {
                return Err(usage_error(
                    "shell command exceeds 1 MiB or contains a NUL byte",
                ));
            }
            let exit_code = if *status == "-" {
                None
            } else {
                Some(
                    status
                        .parse()
                        .map_err(|error| usage_error(format!("invalid status: {error}")))?,
                )
            };
            let record = ShellCommandRecord {
                cursor: 0,
                object_id: None,
                id: (*id).to_owned(),
                actor: "human".to_owned(),
                session: (*session).to_owned(),
                run_id: None,
                tool_call_id: None,
                output_object_id: None,
                command,
                cwd: PathBuf::from(cwd),
                started_ms: started
                    .parse()
                    .map_err(|error| usage_error(format!("invalid start time: {error}")))?,
                completed_ms: if exit_code.is_some() {
                    Some(completed.parse().map_err(|error| {
                        usage_error(format!("invalid completion time: {error}"))
                    })?)
                } else {
                    None
                },
                exit_code,
                outcome: if exit_code.is_some() {
                    "completed"
                } else {
                    "submitted"
                }
                .to_owned(),
                executed: true,
            };
            append_shell_event(Path::new(database), shell_command_event(session, &record))?;
        }
        ("__shell-history", [database, session, after]) => {
            let after = after
                .parse()
                .map_err(|error| usage_error(format!("invalid cursor: {error}")))?;
            let mut output = io::stdout().lock();
            for record in shell_records(Path::new(database), session, after)? {
                if record.actor != "agent" || !record.executed || record.completed_ms.is_none() {
                    continue;
                }
                write!(
                    output,
                    "{}\0{}\0{}\0",
                    record.cursor, record.id, record.command
                )?;
            }
            write!(output, "done\0\0\0")?;
        }
        (_command, _arguments) => return Err(usage_error("invalid internal shell operation")),
    }
    Ok(0)
}

const ZSH_INTEGRATION: &str = r#"# ANSI foreground shell integration.
[[ -n ${ZSH_VERSION-} && -o interactive ]] || return 0
if [[ ${_ANSI_OWNER-} == $$ && -n ${_ANSI_SESSION-} ]]; then
  if [[ -z @SESSION@ || @SESSION@ == $_ANSI_SESSION ]]; then
    return 0
  fi
fi
typeset _ansi_binding
_ansi_binding=$(@EXECUTABLE@ __shell-bind @DATABASE@ @WORKSPACE@ @SESSION@) || return $?
eval "$_ansi_binding"
unset _ansi_binding
typeset -g _ANSI_EXE=@EXECUTABLE@ _ANSI_DATABASE=@DATABASE@ _ANSI_OWNER=$$
typeset -gx ANSI_SESSION=$_ANSI_SESSION
typeset -gi _ANSI_CURSOR=0 _ANSI_SEQUENCE=0 _ANSI_ACTIVE=0 _ANSI_WARNED=0 _ANSI_STARTED=0 _ANSI_IMPORT_NEEDED=0
typeset -g _ANSI_COMMAND='' _ANSI_CWD='' _ANSI_ID='' _ANSI_COMMAND_SESSION=''
typeset -g _ANSI_IMPORT_NOTICE="$_ANSI_DATABASE.shell-$_ANSI_BINDING.history"
typeset -gA _ANSI_IMPORTED=()
typeset -gi _ANSI_LEASED=0 _ANSI_LEASE_WARNED=0
typeset -g _ANSI_LEASE='' _ANSI_PLUGIN_BIN=''
typeset -gi _ANSI_BRIDGE_R=0 _ANSI_BRIDGE_W=0 _ANSI_BRIDGE_PID=0 _ANSI_TURN_ACTIVE=0 _ANSI_TURN_YOLO=0 _ANSI_STAGED_LINE=0
typeset -g _ANSI_STAGED_ID='' _ANSI_STAGED_CMD='' _ANSI_RUNNING_ID=''
typeset -gi _ANSI_TURN_INTERRUPTED=0
typeset -gi _ANSI_ACCEPTED_STAGED=0
typeset -g _ANSI_STATUS='' _ANSI_STATUS_DISPLAY=''
typeset -gi _ANSI_INTERRUPT_NOTICE=0 _ANSI_NOTICE_FD=0
zmodload zsh/datetime
zmodload -F zsh/files b:zf_rm
autoload -Uz add-zsh-hook add-zle-hook-widget

ansi() {
  local -a ansi_arguments=( "$@" )
  local -a ansi_store=( --session-store "$_ANSI_DATABASE" )
  local ansi_argument
  local -i ansi_new=0 ansi_new_prompt=0 ansi_help=0 ansi_index=0 ansi_status=0 ansi_yolo=${ANSI_YOLO:-0}
  for ansi_argument in "$@"; do
    (( ++ansi_index ))
    case $ansi_argument in
      --) break ;;
      --session-store|--session-store=*) ansi_store=() ;;
      --new) ansi_new=$ansi_index ;;
      --yolo) ansi_yolo=1 ;;
      --help|-h|--version|-V) ansi_help=1 ;;
    esac
  done
  if (( ansi_new && ! ansi_help )); then
    _ansi_new_session "$@" || return $?
    ansi_arguments[$ansi_new]=()
    (( ansi_new_prompt )) || return 0
  fi
  if (( _ANSI_TURN_ACTIVE )) && kill -0 $_ANSI_BRIDGE_PID 2>/dev/null; then
    if [[ $# -eq 1 && $1 == cancel ]]; then
      _ansi_interrupt_turn
      return 0
    fi
    builtin print -ru2 -- 'ansi: a turn is still running in this shell; ansi cancel stops it'
    return 1
  fi
  if (( ! ansi_help && ! ZSH_SUBSHELL )) && [[ -t 0 || -p /dev/stdin ]] && [[ -t 1 && -t 2 && -o zle ]] && _ansi_bridge_start; then
    local ansi_stage="$_ANSI_DATABASE.stage-$$-$RANDOM"
    command "$_ANSI_EXE" --shell-session "$_ANSI_SESSION" --shell-workspace "$_ANSI_WORKSPACE" "${ansi_store[@]}" --shell-stage "$ansi_stage" "${ansi_arguments[@]}" || ansi_status=$?
    if [[ -f $ansi_stage ]]; then
      local ansi_submitted
      ansi_submitted=$(<"$ansi_stage")
      builtin zf_rm -f -- "$ansi_stage"
      _ANSI_TURN_ACTIVE=1 _ANSI_TURN_YOLO=$ansi_yolo _ANSI_TURN_INTERRUPTED=0
      _ANSI_STATUS='thinking · 0s'
      builtin print -u $_ANSI_BRIDGE_W -r -- "follow $ansi_submitted"
    fi
    return $ansi_status
  fi
  command "$_ANSI_EXE" --shell-session "$_ANSI_SESSION" --shell-workspace "$_ANSI_WORKSPACE" "${ansi_store[@]}" --shell-history-notice "$_ANSI_IMPORT_NOTICE" "${ansi_arguments[@]}" || ansi_status=$?
  [[ -f $_ANSI_IMPORT_NOTICE ]] && _ANSI_IMPORT_NEEDED=1
  return $ansi_status
}

# The bridge stages each of a turn's commands at this prompt and returns what
# the command wrote to ~result to the model. It is a coprocess; the line
# editor watches its pipe.
_ansi_bridge_start() {
  if (( _ANSI_BRIDGE_PID )) && kill -0 $_ANSI_BRIDGE_PID 2>/dev/null; then
    return 0
  fi
  _ansi_bridge_stop
  coproc command "$_ANSI_EXE" __shell-bridge "$_ANSI_DATABASE" "$_ANSI_WORKSPACE" "$_ANSI_SESSION" || return 1
  _ANSI_BRIDGE_PID=$!
  disown 2>/dev/null
  exec {_ANSI_BRIDGE_R}<&p {_ANSI_BRIDGE_W}>&p
  local ansi_line
  if ! IFS= read -r -u $_ANSI_BRIDGE_R -t 10 ansi_line || [[ $ansi_line != ready ]]; then
    _ansi_bridge_stop
    return 1
  fi
  zle -F -w $_ANSI_BRIDGE_R _ansi_bridge_handle
  return 0
}

_ansi_bridge_stop() {
  (( _ANSI_BRIDGE_R )) && { zle -F $_ANSI_BRIDGE_R 2>/dev/null; exec {_ANSI_BRIDGE_R}<&-; }
  (( _ANSI_BRIDGE_W )) && exec {_ANSI_BRIDGE_W}>&-
  (( _ANSI_BRIDGE_PID )) && kill $_ANSI_BRIDGE_PID 2>/dev/null
  _ANSI_BRIDGE_R=0 _ANSI_BRIDGE_W=0 _ANSI_BRIDGE_PID=0 _ANSI_TURN_ACTIVE=0 _ANSI_STAGED_LINE=0
  _ANSI_STAGED_ID='' _ANSI_STAGED_CMD=''
  _ANSI_TURN_INTERRUPTED=0
}

_ansi_bridge_handle() {
  local ansi_line
  if ! IFS= read -r -u $1 ansi_line; then
    _ansi_bridge_stop
    zle -M -- 'ansi: the shell bridge stopped'
    return 0
  fi
  local -a ansi_parts
  ansi_parts=(${=ansi_line})
  if (( _ANSI_TURN_INTERRUPTED )) && [[ $ansi_parts[1] != done ]]; then
    case $ansi_parts[1] in
      stage) builtin zf_rm -f -- "$ansi_parts[4]" ;;
      commentary|answer) builtin zf_rm -f -- "$ansi_parts[2]" ;;
    esac
    return 0
  fi
  case $ansi_parts[1] in
    status) _ansi_show_status "${ansi_line#status }" ;;
    stage)  _ansi_stage "$ansi_parts[2]" "$ansi_parts[3]" "$ansi_parts[4]" "$ansi_parts[5]" ;;
    commentary)
      zle -I
      builtin print
      builtin print -Pn -- '%F{8}ansi%f '
      builtin print -r -- "$(<"$ansi_parts[2]")"
      builtin print
      builtin zf_rm -f -- "$ansi_parts[2]"
      zle -R
      ;;
    answer)
      zle -I
      if ! (( $+commands[glow] )) || ! command glow --pager=false --tui=false - < "$ansi_parts[2]"; then
        builtin print -r -- "✦ $(<"$ansi_parts[2]")"
      fi
      builtin zf_rm -f -- "$ansi_parts[2]"
      ;;
    error)  zle -I; builtin print -ru2 -- "ansi: ${ansi_line#error }" ;;
    done)
      _ANSI_TURN_ACTIVE=0 _ANSI_TURN_YOLO=0 _ANSI_TURN_INTERRUPTED=0
      _ANSI_STATUS=''
      if [[ -n $_ANSI_STAGED_ID ]]; then
        if [[ $BUFFER == "$_ANSI_STAGED_CMD" ]]; then
          BUFFER='' CURSOR=0
        fi
        _ANSI_STAGED_ID='' _ANSI_STAGED_CMD='' _ANSI_STAGED_LINE=0
      fi
      zle -M -- ''
      _ansi_prompt_status
      zle -R
      ;;
  esac
  return 0
}

_ansi_show_status() {
  _ANSI_STATUS=$1
  _ansi_prompt_status
  zle -R
}

_ansi_prompt_status() {
  if [[ -n $_ANSI_STATUS_DISPLAY && $POSTDISPLAY == "$_ANSI_STATUS_DISPLAY" ]]; then
    POSTDISPLAY=''
  fi
  region_highlight=( "${(@)region_highlight:#* memo=ansi-status}" )
  _ANSI_STATUS_DISPLAY=''
  [[ -z $BUFFER && -z $POSTDISPLAY ]] || return 0
  local ansi_status=''
  if (( _ANSI_NOTICE_FD )); then
    ansi_status=interrupted
  elif [[ -n $_ANSI_STAGED_ID ]]; then
    ansi_status=waiting
  elif (( _ANSI_TURN_ACTIVE && ! _ANSI_TURN_INTERRUPTED )); then
    ansi_status=$_ANSI_STATUS
  fi
  [[ -n $ansi_status ]] || return 0
  _ANSI_STATUS_DISPLAY="ansi · $ansi_status"
  POSTDISPLAY=$_ANSI_STATUS_DISPLAY
  region_highlight+=( "0 ${#POSTDISPLAY} ${ZSH_AUTOSUGGEST_HIGHLIGHT_STYLE:-fg=8} memo=ansi-status" )
}

_ansi_prompt_init() {
  if (( _ANSI_INTERRUPT_NOTICE )); then
    _ANSI_INTERRUPT_NOTICE=0
    if (( _ANSI_NOTICE_FD )); then
      zle -F $_ANSI_NOTICE_FD
      exec {_ANSI_NOTICE_FD}<&-
    fi
    exec {_ANSI_NOTICE_FD}< <(command sleep 1.5)
    zle -F -w $_ANSI_NOTICE_FD _ansi_notice_expired
  fi
  _ansi_prompt_status
}

_ansi_notice_expired() {
  zle -F $1
  exec {_ANSI_NOTICE_FD}<&-
  _ANSI_NOTICE_FD=0
  _ansi_prompt_status
  zle -R
}

_ansi_stage() {
  local ansi_cmd
  ansi_cmd=$(<"$3")
  builtin zf_rm -f -- "$3"
  _ANSI_STAGED_ID=$1 _ANSI_STAGED_CMD=$ansi_cmd
  _ANSI_IMPORTED[$2]=1
  hash -d result="$4"
  builtin print -rS -- "$ansi_cmd"
  if [[ -z $BUFFER ]]; then
    _ansi_stage_line
  fi
}

_ansi_stage_line() {
  BUFFER=$_ANSI_STAGED_CMD
  CURSOR=${#BUFFER}
  _ANSI_STAGED_LINE=1
  if (( ${+widgets[zle-line-pre-redraw]} )); then
    zle zle-line-pre-redraw -w
  fi
  zle -R
  if (( _ANSI_TURN_YOLO )); then
    command "$_ANSI_EXE" __shell-kick 2>/dev/null || zle -M -- 'ansi: press Enter to run the staged command'
  fi
}

_ansi_line_finish() {
  _ANSI_ACCEPTED_STAGED=0
  if [[ -n $_ANSI_STAGED_ID && $BUFFER == "$_ANSI_STAGED_CMD" ]]; then
    _ANSI_ACCEPTED_STAGED=1
  fi
}

_ansi_interrupt_turn() {
  (( _ANSI_TURN_ACTIVE && ! _ANSI_TURN_INTERRUPTED )) || return 0
  _ANSI_TURN_INTERRUPTED=1 _ANSI_STAGED_LINE=0 _ANSI_TURN_YOLO=0
  _ANSI_INTERRUPT_NOTICE=1 _ANSI_STATUS=''
  _ANSI_STAGED_ID='' _ANSI_STAGED_CMD=''
  builtin print -u $_ANSI_BRIDGE_W -r -- 'cancel'
}

_ansi_writes_result() {
  local -a ansi_words=( ${(z)1} )
  local ansi_word ansi_previous=''
  local -i ansi_command_start=1 ansi_tee=0
  for ansi_word in "${ansi_words[@]}"; do
    if [[ $ansi_word == '~result' ]]; then
      case ${ansi_previous##<->} in
        '>'|'>>'|'>|'|'>!'|'>>|'|'>>!'|'>&'|'>>&'|'>&!'|'>&|'|'>>&!'|'>>&|'|'&>'|'&>>') return 0 ;;
        '<'|'<<'|'<<-'|'<<<'|'<&') ;;
        *) (( ansi_tee )) && return 0 ;;
      esac
    fi
    case $ansi_word in
      '|'|'|&'|'||'|'&&'|';'|'&'|'('|')'|'{'|'}'|$'\n') ansi_command_start=1 ansi_tee=0 ;;
      *)
        if (( ansi_command_start )); then
          case ${(Q)ansi_word} in
            command|builtin|noglob|nocorrect) ;;
            tee|*/tee) ansi_tee=1 ansi_command_start=0 ;;
            *) ansi_command_start=0 ;;
          esac
        fi
        ;;
    esac
    ansi_previous=$ansi_word
  done
  return 1
}

_ansi_lease() {
  local ansi_lease
  local -i ansi_status=0
  ansi_lease=$(command "$_ANSI_EXE" __shell-lease "$_ANSI_DATABASE" "$_ANSI_WORKSPACE" "$_ANSI_SESSION" "$$" 2>/dev/null) || ansi_status=$?
  if (( ansi_status == 3 )); then
    return 0
  elif (( ansi_status )); then
    (( _ANSI_LEASE_WARNED )) || builtin print -ru2 -- 'ansi: plugins are unavailable in this shell'
    _ANSI_LEASE_WARNED=1
    return 1
  fi
  eval "$ansi_lease"
  _ANSI_LEASED=1
  return 0
}

_ansi_release() {
  [[ -n $_ANSI_LEASE ]] || return 0
  command "$_ANSI_EXE" __shell-release "$_ANSI_DATABASE" "$_ANSI_LEASE" >/dev/null 2>&1
  path=(${path:#$_ANSI_PLUGIN_BIN})
  unset ANSI_PLUGIN_SOCKET ANSI_PLUGIN_TOKEN
  _ANSI_LEASE='' _ANSI_PLUGIN_BIN='' _ANSI_LEASED=0
}

_ansi_new_session() {
  if (( ZSH_SUBSHELL )); then
    builtin print -ru2 -- 'ansi: --new must run in the owning shell, outside a pipeline or subshell'
    return 2
  fi
  if (( _ANSI_IMPORT_NEEDED )) || [[ -f $_ANSI_IMPORT_NOTICE ]]; then
    _ansi_import_history || return $?
  fi
  _ansi_release
  local ansi_binding
  ansi_binding=$(command "$_ANSI_EXE" __shell-new --shell-session "$_ANSI_SESSION" --shell-workspace "$_ANSI_WORKSPACE" --session-store "$_ANSI_DATABASE" "$@") || return $?
  eval "$ansi_binding"
  ANSI_SESSION=$_ANSI_SESSION
  _ANSI_IMPORT_NOTICE="$_ANSI_DATABASE.shell-$_ANSI_BINDING.history"
  _ANSI_CURSOR=0 _ANSI_SEQUENCE=0 _ANSI_WARNED=0 _ANSI_IMPORT_NEEDED=0
  _ANSI_IMPORTED=()
}

_ansi_record() {
  builtin print -rn -- "$1" | command "$_ANSI_EXE" __shell-record "$_ANSI_DATABASE" "$7" "$4" "$2" "$3" "$5" "$6" 2>/dev/null
}

_ansi_preexec() {
  if [[ -n $_ANSI_STAGED_ID ]]; then
    if (( _ANSI_ACCEPTED_STAGED )); then
      _ANSI_STAGED_LINE=0 _ANSI_ACTIVE=0
      _ANSI_RUNNING_ID=$_ANSI_STAGED_ID
      _ANSI_STAGED_ID='' _ANSI_STAGED_CMD=''
      builtin print -u $_ANSI_BRIDGE_W -r -- "begin $_ANSI_RUNNING_ID"
      export ANSI_AGENT_EXECUTION=1
      return 0
    fi
    if _ansi_writes_result "$1"; then
      _ansi_interrupt_turn
    fi
  fi
  [[ -n $1 ]] || return 0
  local LC_ALL=C
  if (( ${#1} > 1048576 )) || [[ $1 == *$'\0'* ]]; then
    builtin print -ru2 -- 'ansi: command capture skipped a source over 1 MiB or containing NUL'
    _ANSI_ACTIVE=0
    return 0
  fi
  _ANSI_COMMAND=$1
  _ANSI_CWD=$PWD
  _ANSI_STARTED=$(( EPOCHREALTIME * 1000 ))
  (( ++_ANSI_SEQUENCE ))
  _ANSI_ID="$_ANSI_BINDING:$_ANSI_SEQUENCE"
  _ANSI_COMMAND_SESSION=$_ANSI_SESSION
  _ANSI_ACTIVE=1
  return 0
}

_ansi_import_history() {
  local cursor identity source
  local -i complete=0
  builtin zf_rm -f -- "$_ANSI_IMPORT_NOTICE" || return 1
  while IFS= read -r -d '' cursor && IFS= read -r -d '' identity && IFS= read -r -d '' source; do
    if [[ $cursor == done ]]; then
      complete=1
      break
    fi
    [[ -n ${_ANSI_IMPORTED[$identity]-} ]] || {
      builtin print -rS -- "$source" || return 1
      _ANSI_IMPORTED[$identity]=1
    }
    _ANSI_CURSOR=$cursor
  done < <(command "$_ANSI_EXE" __shell-history "$_ANSI_DATABASE" "$_ANSI_SESSION" "$_ANSI_CURSOR" 2>/dev/null)
  if (( complete )); then
    _ANSI_IMPORT_NEEDED=0
    return 0
  fi
  builtin print -ru2 -- 'ansi: history import is incomplete; retrying at the next prompt'
  _ANSI_IMPORT_NEEDED=1
  return 1
}

_ansi_precmd() {
  local ansi_status=$?
  local -i ansi_finished=$(( EPOCHREALTIME * 1000 ))
  if [[ -n $_ANSI_RUNNING_ID ]]; then
    unset ANSI_AGENT_EXECUTION
    builtin print -u $_ANSI_BRIDGE_W -r -- "done $_ANSI_RUNNING_ID $ansi_status $PWD"
    _ANSI_RUNNING_ID=''
  fi
  if (( $+functions[compdef] )) && [[ ${_comps[ansi]-} != _ansi ]]; then
    compdef _ansi ansi
  fi
  if (( _ANSI_ACTIVE )); then
    _ANSI_ACTIVE=0
    if _ansi_record "$_ANSI_COMMAND" "$_ANSI_CWD" "$_ANSI_STARTED" "$_ANSI_ID" "$ansi_status" "$ansi_finished" "$_ANSI_COMMAND_SESSION"; then
      _ANSI_WARNED=0
    else
      (( _ANSI_WARNED )) || builtin print -ru2 -- 'ansi: command capture is unavailable; the command was not recorded'
      _ANSI_WARNED=1
    fi
  fi
  if (( _ANSI_IMPORT_NEEDED )) || [[ -f $_ANSI_IMPORT_NOTICE ]]; then
    _ansi_import_history
  fi
  (( ZSH_SUBSHELL || _ANSI_LEASED )) || _ansi_lease
  return 0
}

_ansi_exit() {
  (( ZSH_SUBSHELL )) && return 0
  _ansi_release
  _ansi_bridge_stop
  builtin zf_rm -f -- "$_ANSI_IMPORT_NOTICE"
}

add-zsh-hook preexec _ansi_preexec
add-zsh-hook precmd _ansi_precmd
add-zsh-hook zshexit _ansi_exit
zle -N _ansi_bridge_handle
zle -N _ansi_notice_expired
add-zle-hook-widget line-init _ansi_prompt_init
add-zle-hook-widget line-pre-redraw _ansi_prompt_status
add-zle-hook-widget line-finish _ansi_line_finish
"#;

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
    invocation: Option<InvocationContext>,
    workspace: PathBuf,
    database: PathBuf,
    ephemeral: Option<tempfile::TempDir>,
    agent: InteractiveAgent,
    model: Option<ansi_manifest::ModelSpec>,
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

fn resolve_launch(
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
                strict_filter: strict_filter_input(),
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
                    strict_filter: strict_filter_input(),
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
fn open_host(launch: SessionLaunch) -> Result<(InteractiveHost, String), CliError> {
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
    header: &str,
    output: &mut CliOutput,
    prompt: String,
    shell_bound: bool,
) -> Result<u8, CliError> {
    let turn = backend.next_turn();
    if output.is_human() {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "{header}\n")?;
        writeln!(stdout, "{turn} │ {prompt}")?;
        stdout.flush()?;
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
        render_resume_guidance(backend.session_display_name());
    }
    Ok(exit_code)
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
    fn job(cancelled: Arc<AtomicBool>, received: Arc<AtomicUsize>) -> io::Result<Self> {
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
    use std::io::{self, Write as _};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{MAX_STDIN_BYTES, read_prompt_input, resolve_prompt_input};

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
