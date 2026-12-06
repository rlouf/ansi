//! Parses the command line and dispatches to the session runner or a subcommand.

use std::env;
use std::io::{self, IsTerminal as _, Write as _};
use std::process::ExitCode;

use clap::parser::ValueSource;
use clap::{ArgMatches, Args as _, CommandFactory, FromArgMatches};
use clap_complete::Shell;

use super::acp::run_acp;
use super::args::{
    Cli, CliSessionArgs, Command, RuntimeArgs, RuntimeCommand, SharedArgs, root_command,
};
use super::delegation::{delegates, run_cancel, run_delegation};
use super::init::{run_init, run_inline_onboarding};
use super::inspect::{run_journal, run_ls, run_queue, run_rename, run_show};
use super::new::run_new;
use super::ninep::run_ninep;
use super::ops::{EventsCommand, run_agents, run_doctor, run_events, run_models};
use super::output::EventEncoding;
use super::plugins::run_plugins;
use super::serve::{run_restart, run_serve, run_status, run_stop};
use super::session::run_session;
use super::shell::{run_history, run_shell_control};
use super::shim::run_shell_helper;
use super::{CliError, OutputFormat, io_error, usage_error};
use crate::ui::terminal::{stderr_is_terminal, zsh};

/// Runs the `ansi` command line and returns the process exit code.
///
/// # Examples
///
/// ```no_run
/// use std::process::ExitCode;
///
/// fn main() -> ExitCode {
///     ansi_cli::run_coding_cli()
/// }
/// ```
pub fn run_coding_cli() -> ExitCode {
    let arguments = env::args_os().collect::<Vec<_>>();
    if let Some(program) = helper_program(&arguments) {
        let mut argv = Vec::with_capacity(arguments.len().saturating_sub(1));
        for argument in arguments.iter().skip(1) {
            argv.push(argument.to_string_lossy().into_owned());
        }
        return run_shell_helper(&program, argv);
    }
    let literal_prompt = arguments.iter().any(|argument| argument == "--");
    if let Some(command) = arguments.get(1).and_then(|argument| argument.to_str())
        && command.starts_with("__shell-")
    {
        return report_result(run_shell_control(command, &arguments[2..]));
    }
    let matches = root_command().get_matches_from(&arguments);
    let cli = Cli::from_arg_matches(&matches).expect("clap matches must decode into the CLI");
    if let Err(error) = protect_root_command_typos(&cli, literal_prompt) {
        return report_result(Err(error));
    }
    if let Some(Command::Acp(args)) = &cli.command
        && args.connect.is_some()
    {
        return report_result(execute(cli, &matches));
    }
    let automatic = match &cli.command {
        None => true,
        Some(
            Command::Acp(_)
            | Command::Spawn(_)
            | Command::Attach(_)
            | Command::Run(_)
            | Command::Send(_)
            | Command::Cancel(_)
            | Command::Wait(_)
            | Command::Rename(_)
            | Command::Runtime(RuntimeArgs {
                command: RuntimeCommand::Serve(_) | RuntimeCommand::Restart,
            }),
        ) => true,
        Some(Command::Events(args)) => matches!(
            args.command,
            Some(EventsCommand::Emit(_) | EventsCommand::Requeue(_))
        ),
        Some(
            Command::History(_)
            | Command::Completions(_)
            | Command::Runtime(RuntimeArgs {
                command:
                    RuntimeCommand::Status(_)
                    | RuntimeCommand::Stop
                    | RuntimeCommand::Queue(_)
                    | RuntimeCommand::Journal(_),
            })
            | Command::Ls(_)
            | Command::Show(_)
            | Command::Init(_)
            | Command::New(_)
            | Command::Models(_)
            | Command::Agents(_)
            | Command::Doctor(_)
            | Command::NineP(_)
            | Command::Plugins(_),
        ) => false,
    };
    let has_controller_override =
        env::var_os("ANSI_SHELL_CONTROLLER").is_some_and(|value| !value.is_empty());
    if automatic && !has_controller_override {
        // A missing --workspace is a usage error whether or not the VM is
        // prepared; check it before setup resolves the path.
        if let Some(workspace) = &cli.shared.workspace
            && let Err(error) = super::session::require_workspace_directory(workspace)
        {
            return report_result(Err(error));
        }
        // Fail fast on missing/invalid model configuration before downloading
        // or building the VM image — or launch inline setup in an interactive TTY.
        match precheck_model_before_vm(&cli) {
            Ok(None) => {}
            Ok(Some(code)) => return ExitCode::from(code),
            Err(error) => return report_result(Err(error)),
        }
        // Skip VM setup when a live VM-enabled daemon already serves the
        // target database (except `runtime serve`/`runtime restart`/`--ephemeral`,
        // which launch a runtime of their own), or when a session-targeted
        // command names a missing session that will fail before starting a daemon.
        let needs_vm_launch = command_needs_vm_launch(&cli);
        if needs_vm_launch {
            let extra_runners: &[&str] = match &cli.command {
                Some(Command::Run(args)) => match args.runner {
                    super::args::InteractiveRunner::Claude => &["claude"],
                    super::args::InteractiveRunner::Codex => &["codex"],
                    super::args::InteractiveRunner::Bash => &[],
                },
                _ => &[],
            };
            let setup = cli.shared.workspace().and_then(|workspace| {
                super::vm::prepare(&workspace, extra_runners).map_err(CliError::from)
            });
            if let Err(error) = setup {
                return report_result(Err(error));
            }
        }
    }
    let result = execute(cli, &matches);
    report_result(result)
}

fn command_needs_vm_launch(cli: &Cli) -> bool {
    match &cli.command {
        Some(Command::Runtime(RuntimeArgs {
            command: RuntimeCommand::Serve(_) | RuntimeCommand::Restart,
        })) => true,
        Some(Command::Acp(args)) if args.ephemeral => true,
        _ if cli.session.persistence.ephemeral => true,
        Some(Command::Send(args)) => session_store_needs_vm(&cli.shared, &args.session),
        Some(Command::Cancel(args)) => session_store_needs_vm(&cli.shared, &args.id),
        Some(Command::Wait(args)) => session_store_needs_vm(&cli.shared, &args.id),
        Some(Command::Attach(args)) => match args.session.as_deref() {
            Some(selector) => session_store_needs_vm(&cli.shared, selector),
            None => {
                cli.shared.database().is_ok_and(|db| db.exists())
                    && !live_daemon_available(&cli.shared)
            }
        },
        Some(Command::Rename(_)) => {
            cli.shared.database().is_ok_and(|db| db.exists()) && !live_daemon_available(&cli.shared)
        }
        _ => !live_daemon_available(&cli.shared),
    }
}

fn session_store_needs_vm(shared: &SharedArgs, selector: &str) -> bool {
    let Ok(database) = super::session::attachment_database(shared.session_store.clone(), selector)
    else {
        return false;
    };
    ansi_frontend::served_socket(&database)
        .ok()
        .flatten()
        .is_none()
}

fn live_daemon_available(shared: &SharedArgs) -> bool {
    let Ok(database) = shared.database() else {
        return false;
    };
    ansi_frontend::served_socket(&database)
        .ok()
        .flatten()
        .is_some()
}

fn precheck_model_before_vm(cli: &Cli) -> Result<Option<u8>, CliError> {
    let (model_name, agent_slug, allow_default_global_agent) = match &cli.command {
        None => (
            cli.session.model.as_deref(),
            cli.session.agent.as_deref(),
            !cli.session.raw && cli.session.instructions.is_none(),
        ),
        Some(Command::Spawn(args)) => (
            args.model.as_deref().or(cli.session.model.as_deref()),
            args.agent.as_deref().or(cli.session.agent.as_deref()),
            true,
        ),
        Some(Command::Acp(args)) => (args.model.as_deref(), args.agent.as_deref(), true),
        _ => return Ok(None),
    };
    if agent_slug.is_some() && model_name.is_none() {
        // Declared agents may specify their own model profile; let normal load handle it.
        return Ok(None);
    }
    if allow_default_global_agent
        && model_name.is_none()
        && let Ok(Some(default_agent)) = ansi_frontend::ProjectRevision::load_default_global_agent()
        && default_agent.spec.model.is_some()
    {
        return Ok(None);
    }
    let workspace = cli.shared.workspace()?;
    if cli.command.is_none()
        && !delegates(&cli.session)
        && model_name.is_none()
        && agent_slug.is_none()
        && !cli.session.jsonl
        && io::stdin().is_terminal()
        && io::stderr().is_terminal()
        && ansi_frontend::model::is_missing_default_profile(&workspace)
    {
        return run_inline_onboarding(&workspace);
    }
    let spec = model_name.map(ansi_manifest::ModelSpec::new);
    ansi_frontend::model::selection(spec.as_ref(), &workspace)
        .map(|_| None)
        .map_err(|message| CliError::Session { message })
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

/// Recognizes the shell helpers by the name the binary was run as. Only
/// `ansi` and `ansi-*` run the command line: any other name is taken as a
/// helper, so a plugin alias left on a PATH is refused with guidance and
/// never read as a prompt.
fn helper_program(arguments: &[std::ffi::OsString]) -> Option<String> {
    let program = arguments.first()?;
    let program = std::path::Path::new(program).file_name()?.to_str()?;
    if program == "ansi-invoke" {
        return Some(program.to_owned());
    }
    if program == "ansi" || program.starts_with("ansi-") {
        return None;
    }
    Some(program.to_owned())
}

/// A prompt within [`tolerated_distance`] of a command name is almost
/// always a typo; the person can force the literal prompt with `--`.
pub(super) fn protect_root_command_typos(cli: &Cli, literal_prompt: bool) -> Result<(), CliError> {
    if literal_prompt || cli.command.is_some() {
        return Ok(());
    }
    let Some(prompt) = cli.session.prompt.as_deref() else {
        return Ok(());
    };
    let mut suggestion = None;
    let mut best_distance = usize::MAX;
    for subcommand in Cli::command()
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set())
    {
        let name = subcommand.get_name();
        let distance = edit_distance(prompt, name);
        if distance <= tolerated_distance(name) && distance < best_distance {
            suggestion = Some(name.to_owned());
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

/// How many edits away from a command name a prompt may be before it is
/// taken for a typo: two-letter commands require an exact match, and short
/// names are one edit from ordinary words.
const fn tolerated_distance(name: &str) -> usize {
    if name.len() <= 2 {
        0
    } else if name.len() <= 5 {
        1
    } else {
        2
    }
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

fn execute(cli: Cli, matches: &ArgMatches) -> Result<u8, CliError> {
    let Cli {
        shared,
        command,
        session,
    } = cli;
    let Some(command) = command else {
        return run_root(session, shared);
    };
    if let Command::Spawn(mut args) = command {
        reject_non_spawn_run_options(matches)?;
        if args.model.is_none() {
            args.model = session.model.clone();
        }
        if args.agent.is_none() {
            args.agent = session.agent.clone();
        }
        if args.name.is_none() {
            args.name = session.persistence.name.clone();
        }
        return super::session::spawn(args, session, shared);
    }
    reject_run_options(matches)?;
    match command {
        Command::History(args) => run_history(args, shared),
        Command::Cancel(args) => run_cancel(
            shared,
            &args.id,
            args.cascade,
            OutputFormat::from_json_flag(args.json),
        ),
        Command::Send(args) => super::session::send(shared, &args.session, args.text, args.steer),
        Command::Wait(args) => {
            super::session::wait(shared, &args.id, EventEncoding::from_jsonl_flag(args.json))
        }
        Command::Spawn(_) => unreachable!("handled above"),
        Command::Attach(args) => {
            if args.shell {
                super::terminal::run(args, shared)
            } else {
                super::repl::attach(args, shared)
            }
        }
        Command::Run(args) => super::run::run(args, shared),
        Command::Completions(args) => {
            reject_shared_options(&shared, "completions")?;
            let completion = completion_script(args.shell);
            if let Err(error) = io::stdout().write_all(&completion)
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(io_error(error));
            }
            render_completion_guidance(args.shell);
            Ok(0)
        }
        Command::Acp(args) => run_acp(args, shared),
        Command::Runtime(args) => match args.command {
            RuntimeCommand::Serve(args) => run_serve(args, shared),
            RuntimeCommand::Status(args) => {
                run_status(shared, OutputFormat::from_json_flag(args.json))
            }
            RuntimeCommand::Stop => run_stop(shared),
            RuntimeCommand::Restart => run_restart(shared),
            RuntimeCommand::Queue(args) => {
                run_queue(shared, OutputFormat::from_json_flag(args.json))
            }
            RuntimeCommand::Journal(args) => run_journal(args, shared),
        },
        Command::Ls(args) => run_ls(args, shared),
        Command::Show(args) => run_show(args, shared),
        Command::Rename(args) => run_rename(args, shared),
        Command::Plugins(args) => {
            reject_shared_options(&shared, "plugins")?;
            run_plugins(args)
        }
        Command::Init(args) => run_init(args, shared),
        Command::New(args) => run_new(args, shared),
        Command::Models(args) => run_models(args, shared),
        Command::Agents(args) => run_agents(args, shared),
        Command::Events(args) => run_events(args, shared),
        Command::Doctor(args) => run_doctor(shared, OutputFormat::from_json_flag(args.json)),
        Command::NineP(args) => run_ninep(args, shared),
    }
}

/// Runs the root command: a prompt, delegated or in the foreground.
fn run_root(session: CliSessionArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if let Some(workspace) = &shared.workspace {
        super::session::require_workspace_directory(workspace)?;
    }
    if delegates(&session) {
        return run_delegation(session, shared);
    }
    run_session(session, shared)
}

fn reject_shared_options(shared: &SharedArgs, command: &str) -> Result<(), CliError> {
    if shared.workspace.is_some() || shared.session_store.is_some() {
        return Err(usage_error(format!(
            "{command} does not accept workspace or session-store selection"
        )));
    }
    Ok(())
}

/// Refuses a run option beside a subcommand. Every visible root argument
/// but the shared ones is a run option, and clap records which ones the
/// command line set, so an option added to [`CliSessionArgs`] is refused
/// without being listed here.
pub(super) fn reject_run_options(matches: &ArgMatches) -> Result<(), CliError> {
    reject_run_options_except(matches, &[])
}

fn reject_non_spawn_run_options(matches: &ArgMatches) -> Result<(), CliError> {
    reject_run_options_except(matches, &["model", "agent", "name"])
}

fn reject_run_options_except(matches: &ArgMatches, allowed: &[&str]) -> Result<(), CliError> {
    let command = Cli::command();
    let shared = SharedArgs::group_id();
    let shared: Vec<&str> = command
        .get_groups()
        .filter(|group| Some(group.get_id()) == shared.as_ref())
        .flat_map(|group| group.get_args())
        .map(clap::Id::as_str)
        .collect();
    let given = command
        .get_arguments()
        .filter(|argument| !argument.is_hide_set())
        .map(|argument| argument.get_id().as_str())
        .filter(|id| !shared.contains(id) && !allowed.contains(id))
        .any(|id| matches.value_source(id) == Some(ValueSource::CommandLine));
    if given {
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
    zsh::completion_script(&completion).into_bytes()
}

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

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::{Cli, protect_root_command_typos};

    fn guard(prompt: &str) -> Result<(), String> {
        let cli = Cli::try_parse_from(["ansi", prompt]).unwrap();
        protect_root_command_typos(&cli, false).map_err(|error| error.to_string())
    }

    #[test]
    fn root_command_typo_guard_suggests_near_misses_and_allows_prompts_and_escapes() {
        for (typo, expected) in [
            ("completons", "ansi completions"),
            ("renam", "ansi rename"),
            ("sho", "ansi show"),
            ("sent", "ansi send"),
            ("runtme", "ansi runtime"),
        ] {
            assert!(guard(typo).unwrap_err().contains(expected), "{typo}");
        }
        for prompt in [
            "is",
            "as",
            "what",
            "hello",
            "stop",
            "status",
            "explain this repository",
        ] {
            guard(prompt).unwrap();
        }
        let escaped = Cli::try_parse_from(["ansi", "--", "sho"]).unwrap();
        protect_root_command_typos(&escaped, true).unwrap();
        let subcommand = Cli::try_parse_from(["ansi", "runtime", "stop"]).unwrap();
        protect_root_command_typos(&subcommand, false).unwrap();
    }
}
