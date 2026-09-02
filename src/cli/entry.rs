//! Parses the command line and dispatches to one runner.

use std::env;
use std::io::{self, Write as _};
use std::process::ExitCode;

use clap::builder::PossibleValuesParser;
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches};
use clap_complete::Shell;

use crate::runtime::harness::Harness;

use super::args::{Cli, Command};
use super::repl::{CliSessionArgs, run_session};
use super::sessions::run_sessions;
use super::skills::run_skills;
use super::store::run_store;
use super::{CliError, is_human_stdout, usage_error};

/// Runs the standard coding-agent command-line interface.
///
/// The provider receives a profile-selected system prompt followed by native
/// user, assistant, and correlated tool-result messages. The default Pi
/// profile exposes `read`, `bash`, `edit`, and `write`.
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
    let harness = match Harness::builtin() {
        Ok(harness) => harness,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(1);
        }
    };
    run_coding_cli_with(harness)
}

/// Runs the standard CLI using statically composed tools and profiles.
#[must_use]
pub fn run_coding_cli_with(harness: Harness) -> ExitCode {
    let profile_names = harness
        .profile_selectors()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let default_profile = harness.default_profile().map(str::to_owned);
    let command = Cli::command().mut_arg("profile", |argument| {
        configure_profile_argument(argument, &profile_names, default_profile.as_deref())
    });
    let arguments = env::args_os().collect::<Vec<_>>();
    let literal_prompt = arguments.iter().any(|argument| argument == "--");
    let matches = command.get_matches_from(arguments);
    let explicit_run_options = has_explicit_run_options(&matches);
    let cli = Cli::from_arg_matches(&matches).expect("clap matches must decode into the CLI");
    let result = protect_root_command_typos(&cli, literal_prompt)
        .and_then(|()| execute(cli, harness, explicit_run_options));
    let exit_code = match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("error: {error}");
            error.exit_code()
        }
    };
    ExitCode::from(exit_code)
}

fn protect_root_command_typos(cli: &Cli, literal_prompt: bool) -> Result<(), CliError> {
    if literal_prompt || cli.command.is_some() {
        return Ok(());
    }
    let Some(prompt) = cli.session.prompt.as_deref() else {
        return Ok(());
    };
    let mut suggestion = None;
    let mut best_distance = usize::MAX;
    for command in ["completions", "sessions", "skills", "store"] {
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

fn has_explicit_run_options(matches: &clap::ArgMatches) -> bool {
    let option_ids = [
        "provider",
        "base_url",
        "model",
        "reasoning_effort",
        "constraints",
        "profile",
        "trim_historical_tool_results_over",
        "max_prompt_tokens",
        "bearer_token_env",
        "skills",
        "skill_dirs",
    ];
    for id in option_ids {
        if matches.value_source(id) == Some(ValueSource::CommandLine) {
            return true;
        }
    }
    false
}

fn configure_profile_argument(
    argument: clap::Arg,
    profile_names: &[String],
    default_profile: Option<&str>,
) -> clap::Arg {
    let argument = argument
        .value_parser(PossibleValuesParser::new(profile_names.to_vec()))
        .required(default_profile.is_none());
    match default_profile {
        Some(default) => argument.help(format!("Agent behavior profile [default: {default}]")),
        None => argument.help("Agent behavior profile (required by this ansi build)"),
    }
}

fn execute(cli: Cli, harness: Harness, explicit_run_options: bool) -> Result<u8, CliError> {
    let Cli {
        shared,
        command,
        session,
    } = cli;
    match command {
        Some(Command::Completions(args)) => {
            reject_run_options(&session, explicit_run_options)?;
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
        Some(Command::Sessions(args)) => {
            reject_run_options(&session, explicit_run_options)?;
            run_sessions(args, shared)
        }
        Some(Command::Skills(args)) => {
            reject_run_options(&session, explicit_run_options)?;
            if shared.session_store.is_some() {
                return Err(usage_error(
                    "skills commands do not accept session-store selection",
                ));
            }
            run_skills(args, shared.workspace)
        }
        Some(Command::Store(args)) => {
            reject_run_options(&session, explicit_run_options)?;
            if shared.workspace.is_some() {
                return Err(usage_error(
                    "store commands do not accept workspace selection",
                ));
            }
            run_store(args, shared.session_store)
        }
        None => run_session(session, harness, shared),
    }
}

fn reject_run_options(args: &CliSessionArgs, explicit_model_options: bool) -> Result<(), CliError> {
    let persistence = &args.persistence;
    let has_persistence_option = persistence.resume.is_some()
        || persistence.continue_session
        || persistence.name.is_some()
        || persistence.choose_session
        || persistence.ephemeral;
    if args.prompt.is_some()
        || explicit_model_options
        || !args.environment_discovery
        || has_persistence_option
        || args.max_steps.is_some()
        || args.jsonl
    {
        return Err(usage_error(
            "interpreter options cannot be used with an administrative command",
        ));
    }
    Ok(())
}

fn render_completion_guidance(shell: Shell) {
    if !is_human_stdout() {
        return;
    }
    let shell = shell.to_string();
    let guidance = if shell == "bash" {
        "Install for future Bash shells:\n  ansi completions bash > ~/.local/share/bash-completion/completions/ansi\n\nLoad in this shell:\n  source <(ansi completions bash)"
    } else if shell == "elvish" {
        "Load in this Elvish shell:\n  eval (ansi completions elvish | slurp)"
    } else if shell == "fish" {
        "Install for future Fish shells:\n  ansi completions fish > ~/.config/fish/completions/ansi.fish"
    } else if shell == "powershell" {
        "Save and load in PowerShell:\n  ansi completions powershell > ansi.ps1\n  . ./ansi.ps1"
    } else if shell == "zsh" {
        "Install for future Zsh shells:\n  mkdir -p ~/.zfunc\n  ansi completions zsh > ~/.zfunc/_ansi\n  Add ~/.zfunc to fpath before running compinit."
    } else {
        "See `ansi completions --help` for installation guidance."
    };
    eprintln!("\n{guidance}");
}
