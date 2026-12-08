//! Command grammar, namespace clients and the local launcher boundary.
pub mod acp;
pub mod args;
mod completions;
pub mod init;
pub mod inspect;
pub mod new;
pub mod ninep;
pub mod ops;
pub mod output;
pub mod plugins;
mod remote;
pub mod repl;
pub mod serve;
mod shim;
use args::{Cli, Command, root_command};
use clap::FromArgMatches;
use std::os::unix::process::CommandExt;
use std::process::ExitCode;
const SOCKET_VARIABLE: &str = "ANSI_PLUGIN_SOCKET";
const TOKEN_VARIABLE: &str = "ANSI_PLUGIN_TOKEN";
use std::error::Error;
use std::fmt;

use std::io::{self, Write as _};

/// Reports a failed command-line invocation.
#[derive(Debug)]
pub enum CliError {
    /// Reports a downstream reader that closed its stream.
    BrokenPipe,
    /// Reports a terminal, file, or process failure.
    Io {
        /// Stores the diagnostic.
        message: String,
    },
    /// Reports a session or runtime failure.
    Session {
        /// Stores the diagnostic.
        message: String,
    },
    /// Reports invalid arguments.
    Usage {
        /// Stores the diagnostic.
        message: String,
    },
}

/// The exit code of a run whose reader went away, as the shell reports SIGPIPE.
pub const EXIT_BROKEN_PIPE: u8 = 141;
/// The exit code of an invalid command line.
pub const EXIT_USAGE: u8 = 2;
/// The exit code of any other failure.
pub const EXIT_FAILURE: u8 = 1;

impl CliError {
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::BrokenPipe => EXIT_BROKEN_PIPE,
            Self::Usage { message: _message } => EXIT_USAGE,
            Self::Io { message: _message } | Self::Session { message: _message } => EXIT_FAILURE,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BrokenPipe => formatter.write_str("downstream pipe closed"),
            Self::Io { message } => write!(formatter, "terminal I/O failed: {message}"),
            Self::Session { message } | Self::Usage { message } => formatter.write_str(message),
        }
    }
}

impl Error for CliError {}

impl From<io::Error> for CliError {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::BrokenPipe {
            return Self::BrokenPipe;
        }
        Self::Io {
            message: error.to_string(),
        }
    }
}

pub fn usage_error(message: impl Into<String>) -> CliError {
    CliError::Usage {
        message: message.into(),
    }
}

pub fn session_backend_error(error: impl fmt::Display) -> CliError {
    CliError::Session {
        message: error.to_string(),
    }
}

pub fn io_error(error: impl fmt::Display) -> CliError {
    CliError::Io {
        message: error.to_string(),
    }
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

/// Handles namespace-only commands directly and hands local work to the installed runtime.
pub fn run_coding_cli() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    if let Some(program) = helper_program(&args) {
        return shim::run_shell_helper(
            &program,
            args[1..]
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        );
    }
    let first = args.get(1).and_then(|a| a.to_str()).unwrap_or_default();
    let result = if first == "--connect" || first.starts_with("--connect=") {
        remote::run(args)
    } else if first.starts_with("__shell-") {
        launch(args)
    } else {
        let matches = root_command().get_matches_from(&args);
        let cli = Cli::from_arg_matches(&matches).expect("matches validated by clap");
        match cli.command {
            Some(Command::Acp(acp)) => {
                reject_run_options(&matches).and_then(|()| acp::run_acp(acp, cli.shared))
            }
            Some(Command::NineP(ninep)) => {
                reject_run_options(&matches).and_then(|()| ninep::run_ninep(ninep, cli.shared))
            }
            Some(Command::Completions(options)) => reject_run_options(&matches)
                .and_then(|()| completions::run(options.shell, cli.shared)),
            _ => launch(args),
        }
    };
    report_result(result)
}

pub fn report_result(result: Result<u8, CliError>) -> ExitCode {
    let exit_code = match result {
        Ok(exit_code) => exit_code,
        Err(CliError::BrokenPipe) => EXIT_BROKEN_PIPE,
        Err(error) => {
            let _result = writeln!(io::stderr().lock(), "error: {error}");
            error.exit_code()
        }
    };
    ExitCode::from(exit_code)
}

pub fn reject_shared_options(shared: &SharedArgs, command: &str) -> Result<(), CliError> {
    if shared.workspace.is_some() || shared.session_store.is_some() {
        return Err(usage_error(format!(
            "{command} does not accept workspace or session-store selection"
        )));
    }
    Ok(())
}

fn launch(args: Vec<std::ffi::OsString>) -> Result<u8, CliError> {
    let sibling = std::env::current_exe()?.with_file_name("ansi-runtime");
    let error = std::process::Command::new(sibling)
        .arg("local-cli")
        .args(args)
        .exec();
    Err(session_backend_error(format!(
        "cannot launch sibling ansi-runtime for a local command: {error}"
    )))
}
use args::SharedArgs;
use clap::{ArgMatches, Args as _, CommandFactory, parser::ValueSource};
pub fn reject_run_options(matches: &ArgMatches) -> Result<(), CliError> {
    reject_run_options_except(matches, &[])
}

pub fn reject_non_spawn_run_options(matches: &ArgMatches) -> Result<(), CliError> {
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
