//! Runs the leased host-shell tool helper (`ansi-invoke`) over the session's
//! private 9P socket, authenticated by the shell's lease token.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use ansi_ninep::invoke::{InvokeTransport, run_invoke_process};

use crate::host::plugins::{SOCKET_VARIABLE, TOKEN_VARIABLE};

/// Dispatches `ansi-invoke` and rejects stale per-plugin or legacy helper names
/// with guidance.
pub fn run_shell_helper(program: &str, argv: Vec<String>) -> ExitCode {
    if program != "ansi-invoke" {
        eprintln!(
            "{program}: replaced by executable commands under /tools/{program}/TOOL (or `ansi-invoke /tools/{program}/TOOL ...`); \
             to run ansi under another name, name it ansi-{program}"
        );
        return ExitCode::from(2);
    }

    let Ok(socket) = env::var(SOCKET_VARIABLE) else {
        eprintln!("ansi-invoke: only available inside ansi");
        return ExitCode::from(3);
    };
    let Ok(token) = env::var(TOKEN_VARIABLE) else {
        eprintln!("ansi-invoke: this shell holds no tool lease");
        return ExitCode::from(3);
    };
    let transport = InvokeTransport::NinepSocket {
        socket: PathBuf::from(socket),
        actor: token,
    };
    ExitCode::from(run_invoke_process(&transport, &argv))
}
