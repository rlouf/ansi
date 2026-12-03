//! Runs the leased host-shell tool helpers (`call` and `ansi-invoke`) over the
//! session's private 9P socket, authenticated by the shell's lease token.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use ansi_ninep::invoke::{InvokeTransport, run_call_process, run_invoke_process};

use crate::host::plugins::{SOCKET_VARIABLE, TOKEN_VARIABLE};

/// Dispatches shell helper aliases (`call`, `ansi-invoke`) and rejects stale
/// per-plugin binary names with guidance.
pub fn run_shell_helper(program: &str, argv: Vec<String>) -> ExitCode {
    if program != "call" && program != "ansi-invoke" {
        eprintln!(
            "{program}: plugin commands were replaced by /tools/{program}/TOOL (or call /tools/{program}/TOOL JSON); \
             to run ansi under another name, name it ansi-{program}"
        );
        return ExitCode::from(2);
    }

    let Ok(socket) = env::var(SOCKET_VARIABLE) else {
        eprintln!("{program}: only available inside ansi");
        return ExitCode::from(3);
    };
    let Ok(token) = env::var(TOKEN_VARIABLE) else {
        eprintln!("{program}: this shell holds no tool lease");
        return ExitCode::from(3);
    };
    let transport = InvokeTransport::NinepSocket {
        socket: PathBuf::from(socket),
        actor: token,
    };
    let code = if program == "call" {
        run_call_process(&transport, &argv)
    } else {
        run_invoke_process(&transport, &argv)
    };
    ExitCode::from(code)
}
