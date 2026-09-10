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

use crate::host::plugins::{
    InvokeRequest, SOCKET_VARIABLE, TOKEN_VARIABLE,
    protocol::{read_reply, write_request},
};

/// How long a plugin command may run before the shim gives up on its reply.
const BROKER_REPLY_TIMEOUT: Duration = Duration::from_secs(600);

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
    let _timeout = stream.set_read_timeout(Some(BROKER_REPLY_TIMEOUT));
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
