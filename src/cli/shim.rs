//! The plugin shim: `ansi` run under a plugin's name from inside a shell.
//!
//! The shim owns nothing. It forwards its command line to the broker whose
//! socket and lease token the shell's environment names, prints what comes
//! back, writes the one file a command may produce, and exits with the
//! broker's status.

use std::env;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Subcommand};
use serde_json::{Map, Value, json};

use crate::host::plugins::{
    InvokeRequest, SOCKET_VARIABLE, TOKEN_VARIABLE,
    broker::WEB_SEARCH_PROGRAM,
    protocol::{read_reply, write_request},
};

use super::{CliError, session_backend_error};

#[derive(Debug, Args)]
pub(super) struct WebArgs {
    #[command(subcommand)]
    command: WebCommand,
    #[arg(long, global = true, default_value_t = 10, value_parser = clap::value_parser!(u8).range(1..=20))]
    limit: u8,
}

#[derive(Debug, Subcommand)]
enum WebCommand {
    #[command(about = "Search the web through this shell's enabled search capability")]
    Search {
        query: String,
        #[arg(long = "domain")]
        domains: Vec<String>,
        #[arg(long)]
        recency: Option<u64>,
    },
    #[command(about = "Read a web page")]
    Open {
        url: String,
        #[arg(long)]
        line: Option<u64>,
    },
    #[command(about = "Find text in a web page")]
    Find { url: String, pattern: String },
}

impl WebArgs {
    fn params(self) -> Map<String, Value> {
        let Self { command, limit } = self;
        let mut params = Map::new();
        params.insert("limit".to_owned(), Value::from(limit));
        match command {
            WebCommand::Search {
                query,
                domains,
                recency,
            } => {
                params.insert("query".to_owned(), Value::String(query));
                if !domains.is_empty() {
                    params.insert("domains".to_owned(), json!(domains));
                }
                if let Some(recency) = recency {
                    params.insert("recency".to_owned(), Value::from(recency));
                }
            }
            WebCommand::Open { url, line } => {
                params.insert("url".to_owned(), Value::String(url));
                if let Some(line) = line {
                    params.insert("line".to_owned(), Value::from(line));
                }
            }
            WebCommand::Find { url, pattern } => {
                params.insert("url".to_owned(), Value::String(url));
                params.insert("pattern".to_owned(), Value::String(pattern));
            }
        }
        params
    }
}

pub(super) fn run_web(args: WebArgs) -> Result<u8, CliError> {
    let input = Value::Object(args.params()).to_string();
    forward(WEB_SEARCH_PROGRAM, vec![input]).map_err(session_backend_error)
}

/// Runs one plugin command line through the broker.
///
/// Returns the broker's exit status, or 1 when there is no broker to reach:
/// a plugin program is only available inside ansi.
pub fn run_plugin_shim(program: &str, argv: Vec<String>) -> ExitCode {
    match forward(program, argv) {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("{program}: {message}");
            ExitCode::from(1)
        }
    }
}

fn forward(program: &str, argv: Vec<String>) -> Result<u8, String> {
    let socket = env::var(SOCKET_VARIABLE).map_err(|_| "only available inside ansi".to_owned())?;
    let token =
        env::var(TOKEN_VARIABLE).map_err(|_| "this shell holds no plugin lease".to_owned())?;
    let cwd = env::current_dir().map_err(|error| error.to_string())?;
    let stream = UnixStream::connect(&socket)
        .map_err(|error| format!("cannot reach the plugin broker: {error}"))?;
    let _timeout = stream.set_read_timeout(Some(Duration::from_secs(600)));
    let request = InvokeRequest {
        token,
        plugin: program.to_owned(),
        argv,
        cwd: cwd.display().to_string(),
    };
    write_request(&stream, &request).map_err(|error| error.to_string())?;
    let reply = read_reply(&stream).map_err(|error| error.to_string())?;
    if let Some(file) = &reply.file {
        let bytes = file.bytes()?;
        let path = cwd.join(Path::new(&file.path));
        fs::write(&path, bytes).map_err(|error| format!("cannot write {}: {error}", file.path))?;
    }
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(reply.stdout.as_bytes())
        .map_err(|error| error.to_string())?;
    stdout.flush().map_err(|error| error.to_string())?;
    if !reply.stderr.is_empty() {
        let mut stderr = io::stderr().lock();
        stderr
            .write_all(reply.stderr.as_bytes())
            .map_err(|error| error.to_string())?;
    }
    let code = u8::try_from(reply.exit_code).unwrap_or(1);
    Ok(code)
}
