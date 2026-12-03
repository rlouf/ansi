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
    if program == "ansi-invoke" {
        let Ok(socket) = env::var(SOCKET_VARIABLE) else {
            eprintln!("ansi-invoke: only available inside ansi");
            return ExitCode::from(3);
        };
        let Ok(token) = env::var(TOKEN_VARIABLE) else {
            eprintln!("ansi-invoke: this shell holds no tool lease");
            return ExitCode::from(3);
        };
        let transport = ansi_ninep::invoke::InvokeTransport::NinepSocket {
            socket: Path::new(&socket).to_path_buf(),
            actor: token,
        };
        let code = ansi_ninep::invoke::run_invoke(
            &transport,
            &argv,
            &mut io::stdin().lock(),
            &mut io::stdout().lock(),
            &mut io::stderr().lock(),
        );
        return ExitCode::from(code);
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
            let mut printed = std::collections::BTreeSet::new();
            if let Ok(ids) = client.list_actions() {
                for id in ids {
                    printed.insert(id.tool_path());
                }
            } else {
                for server in client.list("tools")? {
                    if server == "help" {
                        continue;
                    }
                    for tool in client.list(&format!("tools/{server}"))? {
                        if tool == "help" {
                            continue;
                        }
                        if let Ok(schema) =
                            client.read(&format!("tools/{server}/{tool}/input.schema.json"))
                            && schema.trim_ascii() != b"false"
                        {
                            printed.insert(format!("/tools/{server}/{tool}"));
                        }
                    }
                }
            }
            for path in printed {
                writeln!(stdout, "{path}")?;
            }
        }
        ["read", path] => {
            if let Some(rest) = path.strip_prefix("/tools/")
                && let Some(service_rel) = rest.strip_suffix("/input.schema.json")
                && let Ok(spec) = client.describe_action(&format!("/.actions/{service_rel}"))
            {
                let mut bytes = serde_json::to_vec(&spec.input_schema).map_err(io::Error::other)?;
                bytes.push(b'\n');
                stdout.write_all(&bytes)?;
            } else if let Some(rest) = path.strip_prefix("/tools/")
                && let Some(service_rel) = rest.strip_suffix("/help")
                && let Ok(spec) = client.describe_action(&format!("/.actions/{service_rel}"))
            {
                let help = ansi_action::cli::render_help(&spec, &spec.id.tool_path());
                stdout.write_all(help.as_bytes())?;
            } else {
                super::ninep::stream_read(&mut client, path, &mut stdout)?;
            }
        }
        ["write", path, data] => client.write(path, data.as_bytes())?,
        ["submit", service, frame] => {
            if let Ok(id) = ansi_action::ActionId::from_path(service)
                && let Ok(req) =
                    serde_json::from_slice::<ansi_action::ActionRequest>(frame.as_bytes())
                && let Ok(reply) = client.invoke_action(&id.protocol_path(), &req)
            {
                match reply {
                    ansi_action::ActionReply::Async { resource_path, .. } => {
                        writeln!(stdout, "{resource_path}")?;
                    }
                    ansi_action::ActionReply::Sync { result, .. } => {
                        let mut bytes = serde_json::to_vec(&result).map_err(io::Error::other)?;
                        bytes.push(b'\n');
                        stdout.write_all(&bytes)?;
                    }
                    ansi_action::ActionReply::Refused { error, .. } => {
                        return Err(io::Error::new(io::ErrorKind::InvalidInput, error.message));
                    }
                }
            } else {
                let receipt = client.submit(service, frame.as_bytes())?;
                stdout.write_all(&receipt)?;
            }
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
