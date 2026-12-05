//! Generic 9P2000.L command-line client (`ansi 9p`) for the runtime namespace.
//!
//! Inside the Linux VM the runtime's 9P tree is mounted as a real filesystem,
//! while macOS hosts cannot `mount -t 9p`. Exposing `ls`, `read`, `write`,
//! `ctl`, and `follow` over `ANSI_9P_SOCKET`, a session's leased plugin socket,
//! or the active runtime socket gives host shells, scripts, and supervised
//! plugin listeners uniform access to every path in `spec/namespace-v0.md`
//! without hand-packing 9P frames.

use std::env;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use ansi_ninep::Client;
use clap::{Args, Subcommand};

use crate::host::plugins::{
    SOCKET_VARIABLE as PLUGIN_SOCKET_VAR, TOKEN_VARIABLE as PLUGIN_TOKEN_VAR,
};

use super::args::SharedArgs;
use super::{CliError, io_error, session_backend_error, usage_error};

/// Environment variable pointing supervised plugin listeners and scripts at the
/// runtime's root 9P2000.L socket.
const NINEP_SOCKET_VAR: &str = "ANSI_9P_SOCKET";

/// `ansi 9p`: interact with the runtime's 9P namespace from host shells and listeners.
#[derive(Debug, Args)]
#[command(
    after_long_help = "Examples:\n  ansi 9p ls\n  ansi 9p read status\n  ansi 9p ctl journal/publish '{\"type\":\"docs.sync\",\"payload\":{}}'\n  ansi 9p ctl consumers/slack/ctl 42\n  ansi 9p follow --after 0 journal/stream\n  ansi 9p --session SESSION ls skills\n  ansi 9p --session SESSION read skills/tidy/SKILL.md\n\nSocket resolution:\n  1. --socket PATH or $ANSI_9P_SOCKET (root attach unless --session or --actor is set)\n  2. $ANSI_PLUGIN_SOCKET + $ANSI_PLUGIN_TOKEN when inside a leased shell\n  3. Active runtime socket for --session-store / $HOME/.ansi/ansi.sqlite"
)]
pub(super) struct NinePArgs {
    #[arg(
        long,
        value_name = "PATH",
        help = "Path to a 9P Unix socket [default: $ANSI_9P_SOCKET or active runtime socket]"
    )]
    pub(super) socket: Option<PathBuf>,
    #[arg(
        long,
        value_name = "SESSION",
        conflicts_with = "actor",
        help = "Attach to a session's namespace on the runtime socket"
    )]
    pub(super) session: Option<String>,
    #[arg(
        long,
        value_name = "ACTOR",
        conflicts_with = "session",
        help = "Walk to an actor or plugin lease token on a private 9P socket"
    )]
    pub(super) actor: Option<String>,
    #[command(subcommand)]
    pub(super) command: NinePCommand,
}

#[derive(Debug, Subcommand)]
pub(super) enum NinePCommand {
    #[command(about = "List directory entries in the 9P tree")]
    Ls(NinePLsArgs),
    #[command(about = "Read a file to stdout until EOF")]
    Read(NinePPathArgs),
    #[command(about = "Write an argument or stdin bytes to a writable file")]
    Write(NinePDataArgs),
    #[command(about = "Write one control line (argument or stdin) and print the reply")]
    Ctl(NinePDataArgs),
    #[command(about = "Follow a growing stream file, printing chunks as they arrive")]
    Follow(NinePFollowArgs),
}

#[derive(Debug, Args)]
pub(super) struct NinePLsArgs {
    #[arg(short = 'l', long, help = "Print mode bits and reported byte size")]
    pub(super) long: bool,
    #[arg(
        value_name = "PATH",
        default_value = "",
        help = "Directory path relative to the attach point [default: root]"
    )]
    pub(super) path: String,
}

#[derive(Debug, Args)]
pub(super) struct NinePPathArgs {
    #[arg(value_name = "PATH", help = "File path relative to the attach point")]
    pub(super) path: String,
}

#[derive(Debug, Args)]
pub(super) struct NinePDataArgs {
    #[arg(
        value_name = "PATH",
        help = "Target file path relative to the attach point"
    )]
    pub(super) path: String,
    #[arg(
        value_name = "DATA",
        help = "Payload to write [reads stdin when omitted]"
    )]
    pub(super) data: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct NinePFollowArgs {
    #[arg(
        long,
        value_name = "OFFSET",
        default_value = "0",
        help = "Initial read offset (for journal/stream and events, the cursor to start after)"
    )]
    pub(super) after: u64,
    #[arg(value_name = "PATH", help = "Stream path relative to the attach point")]
    pub(super) path: String,
}

pub(super) fn run_ninep(args: NinePArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let mut client = connect_client(&args, &shared)?;
    let mut stdout = io::stdout().lock();
    match args.command {
        NinePCommand::Ls(ls) => {
            let entries = client.list(&ls.path).map_err(session_backend_error)?;
            let prefix = ls.path.trim_matches('/');
            for name in entries {
                if ls.long {
                    let full = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{prefix}/{name}")
                    };
                    let (mode, size) =
                        client.mode_and_size(&full).map_err(session_backend_error)?;
                    writeln!(stdout, "{} {:>8} {name}", format_mode(mode), size)?;
                } else {
                    writeln!(stdout, "{name}")?;
                }
            }
            stdout.flush()?;
        }
        NinePCommand::Read(read) => {
            stream_read(&mut client, &read.path, &mut stdout).map_err(map_stream_error)?;
            stdout.flush()?;
        }
        NinePCommand::Write(write) => {
            let bytes = payload_bytes(write.data)?;
            client
                .write(&write.path, &bytes)
                .map_err(session_backend_error)?;
        }
        NinePCommand::Ctl(ctl) => {
            let mut bytes = payload_bytes(ctl.data)?;
            if bytes.is_empty() {
                return Err(usage_error("control input must not be empty"));
            }
            if !bytes.ends_with(b"\n") {
                bytes.push(b'\n');
            }
            let reply = client
                .call(&ctl.path, &bytes)
                .map_err(session_backend_error)?;
            stdout.write_all(&reply)?;
            stdout.flush()?;
        }
        NinePCommand::Follow(follow) => {
            let fid = client
                .open_for_reading(&follow.path)
                .map_err(session_backend_error)?;
            let mut offset = follow.after;
            let result = loop {
                match client.read_fid_at(&fid, offset) {
                    Ok(chunk) if chunk.is_empty() => break Ok(()),
                    Ok(chunk) => {
                        offset = offset.saturating_add(chunk.len() as u64);
                        if let Err(error) = stdout.write_all(&chunk).and_then(|()| stdout.flush()) {
                            break Err(CliError::from(error));
                        }
                    }
                    Err(error) => break Err(session_backend_error(error)),
                }
            };
            let _closed = client.close(fid);
            result?;
        }
    }
    Ok(0)
}

/// Streams a 9P file over a single open handle into `out` in bounded chunks.
pub(super) fn stream_read(
    client: &mut Client,
    path: &str,
    out: &mut impl io::Write,
) -> io::Result<()> {
    let fid = client.open_for_reading(path)?;
    let mut offset = 0_u64;
    let result = loop {
        match client.read_fid_at(&fid, offset) {
            Ok(chunk) if chunk.is_empty() => break Ok(()),
            Ok(chunk) => {
                offset = offset.saturating_add(chunk.len() as u64);
                if let Err(error) = out.write_all(&chunk) {
                    break Err(error);
                }
            }
            Err(error) => break Err(error),
        }
    };
    let _closed = client.close(fid);
    result
}

fn connect_client(args: &NinePArgs, shared: &SharedArgs) -> Result<Client, CliError> {
    let env_socket = env::var_os(NINEP_SOCKET_VAR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if let Some(actor) = &args.actor {
        let socket = if let Some(path) = &args.socket {
            path.clone()
        } else if let Some(path) = env_socket {
            path
        } else if let Some(path) = env::var_os(PLUGIN_SOCKET_VAR)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
        {
            path
        } else {
            served_socket_required(shared)?
        };
        return Client::connect(&socket, actor).map_err(|error| connect_error(&socket, error));
    }

    if let Some(socket) = args.socket.as_ref().or(env_socket.as_ref()) {
        let attach = args.session.as_deref().unwrap_or("");
        return Client::attach(socket, attach).map_err(|error| connect_error(socket, error));
    }

    if args.session.is_none()
        && let (Some(plugin_socket), Some(plugin_token)) = (
            env::var_os(PLUGIN_SOCKET_VAR)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            env::var(PLUGIN_TOKEN_VAR)
                .ok()
                .filter(|value| !value.is_empty()),
        )
    {
        return Client::connect(&plugin_socket, &plugin_token)
            .map_err(|error| connect_error(&plugin_socket, error));
    }

    let socket = served_socket_required(shared)?;
    let attach = args.session.as_deref().unwrap_or("");
    Client::attach(&socket, attach).map_err(|error| connect_error(&socket, error))
}

fn served_socket_required(shared: &SharedArgs) -> Result<PathBuf, CliError> {
    let database = shared.database()?;
    crate::host::served_socket(&database)
        .map_err(session_backend_error)?
        .ok_or_else(|| {
        session_backend_error(
            "no runtime is serving this database; start one with `ansi runtime serve` or pass --socket",
        )
    })
}

fn connect_error(socket: &Path, error: io::Error) -> CliError {
    session_backend_error(format!(
        "cannot connect to 9P socket {}: {error}",
        socket.display()
    ))
}

fn map_stream_error(error: io::Error) -> CliError {
    if error.kind() == io::ErrorKind::BrokenPipe {
        CliError::BrokenPipe
    } else {
        session_backend_error(error)
    }
}

fn payload_bytes(explicit: Option<String>) -> Result<Vec<u8>, CliError> {
    if let Some(data) = explicit {
        return Ok(data.into_bytes());
    }
    let mut bytes = Vec::new();
    io::stdin().read_to_end(&mut bytes).map_err(io_error)?;
    Ok(bytes)
}

fn format_mode(mode: u32) -> String {
    let kind = if mode & 0o170_000 == 0o040_000 {
        'd'
    } else {
        '-'
    };
    let perm = mode & 0o777;
    let triplet = |shift: u32| -> [char; 3] {
        let bits = (perm >> shift) & 0o7;
        [
            if bits & 4 != 0 { 'r' } else { '-' },
            if bits & 2 != 0 { 'w' } else { '-' },
            if bits & 1 != 0 { 'x' } else { '-' },
        ]
    };
    let mut out = String::with_capacity(10);
    out.push(kind);
    for shift in [6, 3, 0] {
        for ch in triplet(shift) {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::format_mode;

    #[test]
    fn format_mode_renders_directories_regular_executables_and_controls() {
        assert_eq!(format_mode(0o040_555), "dr-xr-xr-x");
        assert_eq!(format_mode(0o100_444), "-r--r--r--");
        assert_eq!(format_mode(0o100_555), "-r-xr-xr-x");
        assert_eq!(format_mode(0o100_666), "-rw-rw-rw-");
    }
}
