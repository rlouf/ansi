//! Standalone ACP server. Protocol output exclusively owns stdout.
use ansi_acp::{AcpArgs, AcpError, serve_remote};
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
    if let Some(address) = acp.connect {
        if session_store.is_some() {
            return Err(AcpError::Session("--session-store is local only".into()));
        }
        return serve_remote(&address, acp.agent, workspace);
    }
    ansi_acp::serve_local(acp, workspace, session_store)
}
