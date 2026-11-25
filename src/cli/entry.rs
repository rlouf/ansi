//! Parses the command line and dispatches to the session runner or a subcommand.

use std::env;
use std::io::{self, Write as _};
use std::process::ExitCode;

use clap::parser::ValueSource;
use clap::{ArgMatches, Args as _, CommandFactory, FromArgMatches};
use clap_complete::Shell;

use super::acp::run_acp;
use super::args::{Cli, CliSessionArgs, Command, SharedArgs};
use super::delegation::{delegates, run_cancel, run_delegation};
use super::inspect::{run_agents, run_events, run_journal, run_queue, run_sessions};
use super::learn::run_learn;
use super::ops::{run_blame, run_doctor};
use super::output::EventEncoding;
use super::plugins::run_plugins;
use super::serve::{run_restart, run_serve, run_status, run_stop};
use super::session::run_session;
use super::shell::{run_history, run_shell_control, shell_turn_lock};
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
///     ansi::run_coding_cli()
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
    let matches = Cli::command().get_matches_from(&arguments);
    let cli = Cli::from_arg_matches(&matches).expect("clap matches must decode into the CLI");
    if let Err(error) = protect_root_command_typos(&cli, literal_prompt) {
        return report_result(Err(error));
    }
    let automatic = match &cli.command {
        None => {
            cli.session.shell_session.is_none()
                && !delegates(&cli.session)
                && env::var_os("ANSI_AGENT_EXECUTION").is_none()
        }
        Some(Command::Acp(_) | Command::Spawn(_) | Command::Serve(_) | Command::Restart) => true,
        Some(Command::Learn(args)) => !args.dry_run,
        Some(
            Command::History(_)
            | Command::Attach(_)
            | Command::Cancel(_)
            | Command::Send(_)
            | Command::Wait(_)
            | Command::Completions(_)
            | Command::Status(_)
            | Command::Stop
            | Command::Sessions(_)
            | Command::Agents(_)
            | Command::Events(_)
            | Command::Blame(_)
            | Command::Doctor(_)
            | Command::Journal(_)
            | Command::Queue(_)
            | Command::Plugins(_),
        ) => false,
    };
    if automatic && env::var_os("ANSI_SHELL_CONTROLLER").is_none() {
        // A missing --workspace is a usage error whether or not the VM is
        // prepared; check it before setup resolves the path.
        if let Some(workspace) = &cli.shared.workspace
            && let Err(error) = super::session::require_workspace_directory(workspace)
        {
            return report_result(Err(error));
        }
        let setup = cli.shared.workspace().and_then(|_workspace| {
            super::vm::launch(&arguments)?;
            Ok(())
        });
        if let Err(error) = setup {
            return report_result(Err(error));
        }
    }
    let result = execute(cli, &matches);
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

/// Recognizes the shell helpers by the name the binary was run as. Only
/// `ansi` and `ansi-*` run the command line: any other name is taken as a
/// helper, so a plugin alias left on a PATH is refused with guidance and
/// never read as a prompt.
fn helper_program(arguments: &[std::ffi::OsString]) -> Option<String> {
    let program = arguments.first()?;
    let program = std::path::Path::new(program).file_name()?.to_str()?;
    if program == "ansi-fs" {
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
    for subcommand in Cli::command().get_subcommands() {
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
/// taken for a typo: short names are one edit from ordinary words.
const fn tolerated_distance(name: &str) -> usize {
    if name.len() <= 5 { 1 } else { 2 }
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
    reject_run_options(matches)?;
    match command {
        Command::History(args) => run_history(args, shared),
        Command::Cancel(args) => run_cancel(
            shared,
            &args.id,
            args.cascade,
            OutputFormat::from_json_flag(args.json),
        ),
        Command::Send(args) => super::session::send(shared, &args.session, args.text),
        Command::Wait(args) => {
            super::session::wait(shared, &args.id, EventEncoding::from_jsonl_flag(args.json))
        }
        Command::Spawn(args) => super::session::spawn(args, session, shared),
        Command::Attach(args) => {
            if args.shell {
                super::terminal::run(args, shared)
            } else {
                super::repl::attach(args, shared)
            }
        }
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
        Command::Serve(args) => run_serve(args, shared),
        Command::Status(args) => run_status(shared, OutputFormat::from_json_flag(args.json)),
        Command::Stop => run_stop(shared),
        Command::Restart => run_restart(shared),
        Command::Sessions(args) => run_sessions(args, shared),
        Command::Plugins(args) => {
            reject_shared_options(&shared, "plugins")?;
            run_plugins(args)
        }
        Command::Agents(args) => run_agents(args, shared),
        Command::Events(args) => run_events(args, shared),
        Command::Blame(args) => run_blame(args, shared),
        Command::Doctor(args) => run_doctor(shared, OutputFormat::from_json_flag(args.json)),
        Command::Learn(args) => run_learn(args, shared),
        Command::Journal(args) => run_journal(args, shared),
        Command::Queue(args) => run_queue(shared, OutputFormat::from_json_flag(args.json)),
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
    let _guard = shell_turn_lock(&session, &shared)?;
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
/// without being listed here. The hidden `--shell-*` arguments are the
/// integrated shell's plumbing and ride along with any command.
pub(super) fn reject_run_options(matches: &ArgMatches) -> Result<(), CliError> {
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
        .filter(|id| !shared.contains(id))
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

    use super::{Cli, edit_distance, protect_root_command_typos};

    fn guard(prompt: &str) -> Result<(), String> {
        let cli = Cli::try_parse_from(["ansi", prompt]).unwrap();
        protect_root_command_typos(&cli, false).map_err(|error| error.to_string())
    }

    #[test]
    fn near_misses_of_command_names_are_rejected_with_a_suggestion() {
        assert!(
            guard("completons")
                .unwrap_err()
                .contains("ansi completions")
        );
        assert!(guard("sessons").unwrap_err().contains("ansi sessions"));
        assert!(guard("sto").unwrap_err().contains("ansi stop"));
        assert!(guard("sent").unwrap_err().contains("ansi send"));
        assert!(guard("restat").unwrap_err().contains("ansi restart"));
    }

    #[test]
    fn short_words_two_edits_from_a_short_command_are_prompts() {
        guard("what").unwrap();
        guard("hello").unwrap();
        guard("explain this repository").unwrap();
    }

    #[test]
    fn a_literal_marker_or_a_subcommand_disables_the_guard() {
        let cli = Cli::try_parse_from(["ansi", "--", "sto"]).unwrap();
        protect_root_command_typos(&cli, true).unwrap();
        let cli = Cli::try_parse_from(["ansi", "stop"]).unwrap();
        protect_root_command_typos(&cli, false).unwrap();
    }

    #[test]
    fn edit_distance_counts_insertions_deletions_and_substitutions() {
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("stop", "stop"), 0);
        assert_eq!(edit_distance("héllo", "hello"), 1);
    }
}
