//! Runs the shared call helper and the leased filesystem operations behind
//! it: a 9P client of the session's actor, named by the shell's lease token
//! on the private socket. Reads transfer bounded chunks; output publication
//! stays local.

use std::env;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use ansi_ninep::Client;

use crate::host::plugins::{SOCKET_VARIABLE, TOKEN_VARIABLE};

/// How long a plugin command may run before the shim gives up on its result.
const REPLY_TIMEOUT: Duration = Duration::from_secs(600);

/// Runs the call helper, filesystem transport, helper.
///
/// Returns the helper's process exit status.
pub fn run_shell_helper(program: &str, argv: Vec<String>) -> ExitCode {
    if program == "call" {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(include_str!("../../crates/shell/src/call.sh"))
            .arg("call")
            .args(argv)
            .env("ANSI_CALL_TRANSPORT", "host")
            .exec();
        eprintln!("call: {error}");
        return ExitCode::from(3);
    }
    if program == "ansi-fs" {
        if argv.as_slice() == ["key"] {
            println!("{}", uuid::Uuid::new_v4());
            return ExitCode::SUCCESS;
        }
        if let [action, from, to, force] = argv.as_slice()
            && action == "publish"
        {
            let result = if force == "true" {
                fs::rename(from, to)
            } else {
                fs::hard_link(from, to).and_then(|()| fs::remove_file(from))
            };
            return match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("call: {to}: {error}");
                    ExitCode::from(3)
                }
            };
        }
    } else {
        eprintln!(
            "{program}: plugin commands were replaced by call /tools/{program}/TOOL JSON; \
             to run ansi under another name, name it ansi-{program}"
        );
        return ExitCode::from(2);
    }

    match forward(program, argv) {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("{program}: {message}");
            ExitCode::from(1)
        }
    }
}

fn forward(_program: &str, argv: Vec<String>) -> Result<u8, String> {
    let socket = env::var(SOCKET_VARIABLE).map_err(|_| "only available inside ansi".to_owned())?;
    let token =
        env::var(TOKEN_VARIABLE).map_err(|_| "this shell holds no tool lease".to_owned())?;
    match filesystem(&socket, &token, &argv) {
        Ok(()) => Ok(0),
        Err(error) => {
            eprintln!("call: {error}");
            Ok(3)
        }
    }
}

/// One leased filesystem operation, as the call helper asks for it.
fn filesystem(socket: &str, token: &str, argv: &[String]) -> io::Result<()> {
    let mut client = Client::connect(Path::new(socket), token).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "this shell holds no plugin lease",
            )
        } else {
            io::Error::new(
                error.kind(),
                format!("cannot reach the tool namespace: {error}"),
            )
        }
    })?;
    client.set_reply_timeout(Some(REPLY_TIMEOUT))?;
    let mut stdout = io::stdout().lock();
    let arguments: Vec<&str> = argv.iter().map(String::as_str).collect();
    match arguments.as_slice() {
        ["list"] => {
            for server in client.list("tools")? {
                if server == "help" {
                    continue;
                }
                for tool in client.list(&format!("tools/{server}"))? {
                    if tool == "help" {
                        continue;
                    }
                    let schema =
                        client.read(&format!("tools/{server}/{tool}/input.schema.json"))?;
                    if schema.trim_ascii() != b"false" {
                        writeln!(stdout, "/tools/{server}/{tool}")?;
                    }
                }
            }
        }
        ["read", path] => {
            let mut offset = 0_u64;
            loop {
                let bytes = client.read_at(path, offset)?;
                if bytes.is_empty() {
                    break;
                }
                stdout.write_all(&bytes)?;
                offset += bytes.len() as u64;
            }
        }
        ["write", path, data] => client.write(path, data.as_bytes())?,
        ["submit", service, frame] => {
            let receipt = client.submit(service, frame.as_bytes())?;
            stdout.write_all(&receipt)?;
        }
        _other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid filesystem request ({} arguments)", argv.len()),
            ));
        }
    }
    stdout.flush()
}
