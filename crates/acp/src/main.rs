//! Standalone ACP server. Protocol output exclusively owns stdout.
use ansi_acp::{AcpArgs, AcpError, serve_stdio};
use clap::Parser;
use std::{path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(version, about = "Serve ansi sessions over ACP on stdio")]
struct Options {
    #[arg(short = 'C', long, default_value = ".")]
    workspace: PathBuf,
    #[arg(long, env = "ANSI_SESSION_STORE")]
    session_store: Option<PathBuf>,
    #[command(flatten)]
    acp: AcpArgs,
}

fn main() -> ExitCode {
    match run(Options::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(AcpError::BrokenPipe) => ExitCode::from(141),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(options: Options) -> Result<(), AcpError> {
    let Options {
        workspace,
        session_store,
        acp,
    } = options;
    let workspace = workspace.canonicalize()?;
    let database = match (acp.ephemeral, session_store) {
        (true, _store) => PathBuf::new(),
        (false, Some(path)) => path,
        (false, None) => PathBuf::from(
            std::env::var_os("HOME")
                .ok_or_else(|| AcpError::Session("HOME is not set; pass --session-store".into()))?,
        )
        .join(".ansi/ansi.sqlite"),
    };
    let config = acp
        .config(workspace, database)
        .map_err(|message| AcpError::Session(message.into()))?;
    if std::env::var_os("ANSI_SHELL_CONTROLLER").is_none_or(|value| value.is_empty())
        && (config.ephemeral
            || ansi_frontend::served_socket(&config.database)
                .map_err(AcpError::Session)?
                .is_none())
    {
        ansi_frontend::setup::prepare(&config.default_workspace, &[])?;
    }
    serve_stdio(config)
}
