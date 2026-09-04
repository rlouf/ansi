//! Parses the command line and dispatches to the session runner or a subcommand.

use std::env;
use std::io::{self, Write as _};
use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches};
use clap_complete::Shell;

use super::args::{Cli, Command};
use super::inspect::{run_agents, run_events, run_queue, run_sessions};
use super::plugins::run_plugins;
use super::repl::{CliSessionArgs, run_session};
use super::serve::{run_serve, run_status, run_stop};
use super::shim::run_plugin_shim;
use super::{CliError, usage_error};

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
    let matches = Cli::command().get_matches_from(arguments);
    let cli = Cli::from_arg_matches(&matches).expect("clap matches must decode into the CLI");
    let result = protect_root_command_typos(&cli, literal_prompt).and_then(|()| execute(cli));
    let exit_code = match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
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
        None => run_session(session, shared),
    }
}

fn reject_run_options(args: &CliSessionArgs) -> Result<(), CliError> {
    let persistence = &args.persistence;
    if args.prompt.is_some()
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
