//! Parses the command line and dispatches to the session runner or a subcommand.

use std::env;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches};
use clap_complete::Shell;

use super::args::{Cli, Command, HistoryArgs, InitArgs, SharedArgs};
use super::inspect::{run_agents, run_events, run_queue, run_sessions};
use super::plugins::run_plugins;
use super::repl::{CliSessionArgs, run_session};
use super::serve::{run_serve, run_status, run_stop};
use super::shim::run_plugin_shim;
use super::{CliError, session_backend_error, usage_error};
use crate::host::{
    Backend, Projection, ShellCommandRecord, shell_binding_event, shell_command_event,
};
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
        Some(Command::Web(args)) => {
            reject_run_options(&session)?;
            super::shim::run_web(args)
        }
        Some(Command::Completions(args)) => {
            reject_run_options(&session)?;
            if shared.workspace.is_some() || shared.session_store.is_some() {
                return Err(usage_error(
                    "completions does not accept workspace or session-store selection",
                ));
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
        || args.instructions.is_some()
    {
        return Err(usage_error(
            "session options cannot be used with an administrative command",
        ));
    }
    Ok(())
}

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

fn shell_turn_lock(
    args: &CliSessionArgs,
    shared: &SharedArgs,
) -> Result<Option<std::fs::File>, CliError> {
    if let Ok(terminal) = std::fs::File::open("/dev/tty")
        && let Ok(foreground) = nix::unistd::tcgetpgrp(&terminal)
        && foreground != nix::unistd::getpgrp()
    {
        return Err(usage_error(
            "background agent jobs arrive in v1; run ansi in the foreground",
        ));
    }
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
    io::stdout().write_all(script.as_bytes())?;
    Ok(0)
}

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
    if let Some(parent) = database.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(socket) = super::repl::served_socket(database)? {
        let backend =
            Backend::attach_with_timeout(&socket, database, std::time::Duration::from_millis(250))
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
            append_shell_event(
                database,
                shell_binding_event(&session, &workspace, chrono::Utc::now().timestamp_millis()),
            )?;
            println!(
                "typeset -g _ANSI_SESSION={} _ANSI_WORKSPACE={} _ANSI_BINDING={}",
                shell_words::quote(&session),
                shell_words::quote(&workspace.to_string_lossy()),
                uuid::Uuid::new_v4().simple()
            );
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
zmodload zsh/datetime
zmodload -F zsh/files b:zf_rm
autoload -Uz add-zsh-hook

ansi() {
  local -a ansi_arguments=( "$@" )
  local ansi_argument
  local -i ansi_new=0 ansi_new_prompt=0 ansi_help=0 ansi_index=0 ansi_status=0
  for ansi_argument in "$@"; do
    (( ++ansi_index ))
    case $ansi_argument in
      --) break ;;
      --new) ansi_new=$ansi_index ;;
      --help|-h|--version|-V) ansi_help=1 ;;
    esac
  done
  if (( ansi_new && ! ansi_help )); then
    _ansi_new_session "$@" || return $?
    ansi_arguments[$ansi_new]=()
    (( ansi_new_prompt )) || return 0
  fi
  command "$_ANSI_EXE" --shell-session "$_ANSI_SESSION" --shell-workspace "$_ANSI_WORKSPACE" --session-store "$_ANSI_DATABASE" --shell-history-notice "$_ANSI_IMPORT_NOTICE" "${ansi_arguments[@]}" || ansi_status=$?
  [[ -f $_ANSI_IMPORT_NOTICE ]] && _ANSI_IMPORT_NEEDED=1
  return $ansi_status
}

_ansi_new_session() {
  if (( ZSH_SUBSHELL )); then
    builtin print -ru2 -- 'ansi: --new must run in the owning shell, outside a pipeline or subshell'
    return 2
  fi
  if (( _ANSI_IMPORT_NEEDED )) || [[ -f $_ANSI_IMPORT_NOTICE ]]; then
    _ansi_import_history || return $?
  fi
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
    builtin zf_rm -f -- "$_ANSI_IMPORT_NOTICE" || return 1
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
  return 0
}

_ansi_exit() {
  (( ZSH_SUBSHELL )) || builtin zf_rm -f -- "$_ANSI_IMPORT_NOTICE"
}

add-zsh-hook preexec _ansi_preexec
add-zsh-hook precmd _ansi_precmd
add-zsh-hook zshexit _ansi_exit
"#;
