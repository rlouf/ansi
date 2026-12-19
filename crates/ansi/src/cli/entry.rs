//! Parses the command line and dispatches to the session runner or a subcommand.

use std::env;
use std::io::{self, IsTerminal as _};
use std::process::ExitCode;

use clap::{ArgMatches, CommandFactory, FromArgMatches};

use super::args::{
    Cli, CliSessionArgs, Command, RuntimeArgs, RuntimeCommand, SharedArgs, root_command,
};
use super::delegation::{delegates, run_cancel, run_delegation};
use super::init::{run_init, run_inline_onboarding};
use super::inspect::{run_journal, run_ls, run_queue, run_rename, run_show};
use super::new::run_new;
use super::ops::{EventsCommand, run_agents, run_doctor, run_events, run_models};
use super::output::EventEncoding;
use super::plugins::run_plugins;
use super::serve::{
    RestartArgs, run_reload, run_restart, run_restart_check, run_restart_previous,
    run_restart_with, run_serve, run_status, run_stop,
};
use super::session::run_session;
use super::shell::{run_history, run_shell_control};

use super::{CliError, OutputFormat, usage_error};
use ansi_cli::cli::{
    reject_non_spawn_run_options, reject_run_options, reject_shared_options, report_result,
};

/// Executes a local workspace command after the frontend process handoff.
pub fn run_coding_cli(arguments: Vec<std::ffi::OsString>) -> ExitCode {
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
    let automatic = match &cli.command {
        None => true,
        Some(
            Command::Spawn(_)
            | Command::Attach(_)
            | Command::Run(_)
            | Command::Send(_)
            | Command::Cancel(_)
            | Command::Wait(_)
            | Command::Rename(_)
            | Command::Runtime(RuntimeArgs {
                command:
                    RuntimeCommand::Serve(_)
                    | RuntimeCommand::Restart(RestartArgs {
                        check: false,
                        with: None,
                        ..
                    }),
            }),
        ) => true,
        Some(Command::Events(args)) => matches!(
            args.command,
            Some(EventsCommand::Emit(_) | EventsCommand::Requeue(_))
        ),
        Some(
            Command::History(_)
            | Command::Completions(_)
            | Command::Acp(_)
            | Command::Runtime(RuntimeArgs {
                command:
                    RuntimeCommand::Status(_)
                    | RuntimeCommand::Stop
                    | RuntimeCommand::Reload(_)
                    | RuntimeCommand::Restart(
                        RestartArgs { check: true, .. } | RestartArgs { with: Some(_), .. },
                    )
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
    if automatic && (!has_controller_override || interactive_session(&cli)) {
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
        if !has_controller_override && command_needs_vm_launch(&cli) {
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
            command:
                RuntimeCommand::Serve(_)
                | RuntimeCommand::Restart(RestartArgs {
                    check: false,
                    with: None,
                    ..
                }),
        })) => true,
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

fn interactive_session(cli: &Cli) -> bool {
    cli.command.is_none()
        && !cli.session.jsonl
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal()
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
    if interactive_session(cli)
        && !delegates(&cli.session)
        && model_name.is_none()
        && agent_slug.is_none()
        && ansi_frontend::model::is_missing_default_profile(&workspace)
    {
        return run_inline_onboarding(&workspace);
    }
    let spec = model_name.map(ansi_manifest::ModelSpec::new);
    ansi_frontend::model::selection(spec.as_ref(), &workspace)
        .map(|_| None)
        .map_err(|message| CliError::Session { message })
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
        let distance = ansi_transport::action::cli::levenshtein(prompt, name);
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
        Command::Acp(_) | Command::Completions(_) | Command::NineP(_) => {
            Err(usage_error("this command must run in the ansi frontend"))
        }
        Command::Runtime(args) => match args.command {
            RuntimeCommand::Serve(args) => run_serve(args, shared),
            RuntimeCommand::Status(args) => {
                run_status(shared, OutputFormat::from_json_flag(args.json))
            }
            RuntimeCommand::Stop => run_stop(shared),
            RuntimeCommand::Reload(args) => {
                run_reload(shared, OutputFormat::from_json_flag(args.json))
            }
            RuntimeCommand::Restart(args) if args.with.is_some() => run_restart_with(shared, &args),
            RuntimeCommand::Restart(args) if args.previous => run_restart_previous(shared, &args),
            RuntimeCommand::Restart(args) if args.check => {
                run_restart_check(shared, OutputFormat::from_json_flag(args.json))
            }
            RuntimeCommand::Restart(args) => run_restart(shared, &args),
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
