//! Runs the shared call helper and forwards leased filesystem operations.
//! Native reads transfer bounded binary chunks; output publication stays local.

use std::env;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::time::Duration;

use crate::host::plugins::{
    InvokeRequest, SOCKET_VARIABLE, TOKEN_VARIABLE,
    protocol::{read_reply, write_request},
};

/// How long a plugin command may run before the shim gives up on its reply.
const BROKER_REPLY_TIMEOUT: Duration = Duration::from_secs(600);

/// Runs the call helper, filesystem transport, or native web helper.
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
    } else if program != "web" {
        eprintln!("{program}: plugin commands were replaced by call /tools/{program}/TOOL JSON");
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

fn forward(program: &str, argv: Vec<String>) -> Result<u8, String> {
    let socket = env::var(SOCKET_VARIABLE).map_err(|_| "only available inside ansi".to_owned())?;
    let token =
        env::var(TOKEN_VARIABLE).map_err(|_| "this shell holds no tool lease".to_owned())?;
    let cwd = env::current_dir().map_err(|error| error.to_string())?;
    let reading = program == "ansi-fs" && argv.len() == 2 && argv[0] == "read";
    let mut offset = 0_u64;
    let mut stdout = io::stdout().lock();
    loop {
        let mut argv = argv.clone();
        if reading {
            argv.push(offset.to_string());
        }
        let stream = UnixStream::connect(&socket)
            .map_err(|error| format!("cannot reach the tool broker: {error}"))?;
        stream
            .set_read_timeout(Some(BROKER_REPLY_TIMEOUT))
            .map_err(|error| error.to_string())?;
        let request = InvokeRequest {
            token: token.clone(),
            plugin: program.to_owned(),
            argv,
            cwd: cwd.display().to_string(),
        };
        write_request(&stream, &request).map_err(|error| error.to_string())?;
        let reply = read_reply(&stream).map_err(|error| error.to_string())?;
        if !reply.stderr.is_empty() {
            eprint!("{}", reply.stderr);
        }
        if reply.exit_code != 0 {
            return Ok(u8::try_from(reply.exit_code).unwrap_or(1));
        }
        let bytes = match reply.data {
            Some(data) => data.bytes()?,
            None => reply.stdout.into_bytes(),
        };
        stdout
            .write_all(&bytes)
            .map_err(|error| error.to_string())?;
        stdout.flush().map_err(|error| error.to_string())?;
        if !reading || bytes.is_empty() {
            return Ok(0);
        }
        offset += bytes.len() as u64;
    }
}
