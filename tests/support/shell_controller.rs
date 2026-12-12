//! A host-side stand-in for the VM shell controller, for the tests.
//!
//! The runtime executes agent commands only in a VM, through a controller
//! it speaks the shell protocol to over stdin and stdout. Tests point
//! `ANSI_SHELL_CONTROLLER` at this binary instead, so a runtime starts with
//! no VM prepared and every command runs in a persistent Bash on the host,
//! one per session, starting in the session's workspace.
//!
//! It reads and writes `ansi_shell_protocol` types, the ones the host and
//! the real controller compile against, so its wire format cannot drift
//! from theirs. What it does not do is sandbox: there is no VM, no bwrap,
//! and no actor view, and `terminal` is refused. It is built only as a test
//! fixture and is never installed or packaged.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ansi_shell_protocol::{ErrorCode, PROTOCOL_VERSION, Request, Response, TerminalAction};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

/// A command with no deadline of its own gets an hour.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3600);
/// Separates a command's output from its exit status in Bash's stream.
const MARK: u8 = 0x1e;

type Output = Arc<Mutex<io::Stdout>>;

fn send(output: &Output, response: &Response) {
    let mut line = serde_json::to_vec(response).expect("a response always serializes");
    line.push(b'\n');
    let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
    // A host that stopped reading has gone; there is no one left to tell.
    let _written = output.write_all(&line).and_then(|()| output.flush());
}

fn refusal(id: Option<String>, session: Option<String>, error: impl Into<String>) -> Response {
    Response::Error {
        id,
        session,
        error: error.into(),
        code: None,
    }
}

/// Why a command did not finish with a status.
enum Lost {
    TimedOut(Duration),
    Exited,
}

/// One session: its Bash, and what stops it without waiting for the
/// command it is running.
struct Session {
    group: Pid,
    aborted: AtomicBool,
    shell: Mutex<Shell>,
}

impl Session {
    fn new(shell: Shell) -> Self {
        let pid = i32::try_from(shell.child.id()).expect("a process id fits in i32");
        Self {
            group: Pid::from_raw(pid),
            aborted: AtomicBool::new(false),
            shell: Mutex::new(shell),
        }
    }

    /// Kills Bash and everything it started. A command running in it sees
    /// its output end and reports the shell lost.
    fn kill(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        let _killed = killpg(self.group, Signal::SIGKILL);
    }
}

/// One persistent Bash whose state survives between commands.
struct Shell {
    child: Child,
    input: ChildStdin,
    output: Receiver<Vec<u8>>,
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _killed = self.child.kill();
        let _waited = self.child.wait();
    }
}

impl Shell {
    fn start(workspace: &str, extra_env: &BTreeMap<String, String>) -> io::Result<Self> {
        let directory = if !workspace.is_empty() && Path::new(workspace).is_dir() {
            workspace
        } else {
            "/"
        };
        let inherited = |name: &str, fallback: &str| {
            std::env::var(name).unwrap_or_else(|_missing| fallback.to_owned())
        };
        let home = std::env::var("ANSI_HOST_SHELL_HOME")
            .or_else(|_missing| std::env::var("HOME"))
            .unwrap_or_else(|_missing| "/".to_owned());
        let (mut reader, writer) = io::pipe()?;
        let mut cmd = Command::new("bash");
        cmd.args(["--noprofile", "--norc"])
            .current_dir(directory)
            // The guest clears its environment; nothing of the runtime's leaks in.
            .env_clear()
            .env("HOME", home)
            .env("PATH", inherited("PATH", "/usr/local/bin:/usr/bin:/bin"))
            .env("SHELL", "/bin/bash")
            .env("TMPDIR", inherited("TMPDIR", "/tmp"))
            .env("USER", inherited("USER", "agent"))
            .env("LOGNAME", inherited("LOGNAME", "agent"))
            .env("LANG", "C.UTF-8")
            .env("TERM", "dumb");
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            // One pipe for both streams keeps them in the order Bash wrote.
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .process_group(0)
            .spawn()?;
        let mut input = child.stdin.take().expect("stdin was piped");
        // The VM mounts this session's directory at /workspace. Hooks
        // change back there after executing a command. A host that also
        // has /workspace must never send a test hook to the host checkout.
        if directory != "/" && Path::new("/workspace").is_dir() {
            input.write_all(
                br#"
readonly __ansi_test_workspace="$PWD"
ansi_test_change_directory() {
    if [[ $# == 1 && $1 == /workspace ]]; then
        builtin cd -- "$__ansi_test_workspace"
    else
        builtin cd "$@"
    fi
}
shopt -s expand_aliases
alias cd=ansi_test_change_directory
"#,
            )?;
        }
        let (chunks, output) = mpsc::channel();
        thread::spawn(move || {
            let mut buffer = [0; 65536];
            while let Ok(count @ 1..) = reader.read(&mut buffer) {
                if chunks.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            output,
        })
    }

    /// Runs one command; its exit status and its output, stdout and stderr
    /// together.
    fn run(&mut self, command: &str, timeout: Duration) -> Result<(i32, String), Lost> {
        let token = uuid::Uuid::new_v4().simple().to_string();
        // printf writes the marker from octal escapes, so it never depends
        // on how Bash quotes control characters.
        let script = format!("{{\n{command}\n}}\nprintf '\\036%s\\036{token}\\036\\n' \"$?\"\n");
        if self.input.write_all(script.as_bytes()).is_err() || self.input.flush().is_err() {
            return Err(Lost::Exited);
        }
        let needle = [&[MARK][..], token.as_bytes(), &[MARK]].concat();
        let deadline = Instant::now() + timeout;
        let mut buffer = Vec::new();
        loop {
            if let Some(end) = find(&buffer, &needle) {
                let head = &buffer[..end];
                let start = head.iter().rposition(|byte| *byte == MARK).unwrap_or(0);
                let status = String::from_utf8_lossy(&head[start + 1..])
                    .trim()
                    .parse()
                    .unwrap_or(0);
                let output = String::from_utf8_lossy(&head[..start]).into_owned();
                return Ok((status, output));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Lost::TimedOut(timeout));
            }
            match self.output.recv_timeout(remaining) {
                Ok(chunk) => buffer.extend(chunk),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Lost::Exited),
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

type Sessions = Arc<Mutex<BTreeMap<String, Arc<Session>>>>;

fn exec(
    output: &Output,
    sessions: &Sessions,
    id: String,
    session: String,
    command: &str,
    timeout: Duration,
) {
    let shell = sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&session)
        .cloned();
    let Some(shell) = shell else {
        send(output, &refusal(Some(id), Some(session), "unknown session"));
        return;
    };
    let result = shell
        .shell
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .run(command, timeout);
    let response = match result {
        Ok((status, text)) => Response::Result {
            id,
            session: Some(session),
            exit_code: Some(status),
            output: text,
            error: None,
            code: None,
            terminal: false,
        },
        Err(lost) => {
            let (error, code) = match lost {
                Lost::TimedOut(timeout) => {
                    shell.kill();
                    (
                        format!("command timed out after {} ms", timeout.as_millis()),
                        Some(ErrorCode::TimedOut),
                    )
                }
                Lost::Exited if shell.aborted.load(Ordering::SeqCst) => {
                    ("shell session aborted".to_owned(), None)
                }
                Lost::Exited => ("shell exited".to_owned(), None),
            };
            Response::Result {
                id,
                session: Some(session),
                exit_code: None,
                output: String::new(),
                error: Some(error),
                code,
                terminal: true,
            }
        }
    };
    send(output, &response);
}

fn remove(sessions: &Sessions, session: &str) {
    let shell = sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(session);
    if let Some(shell) = shell {
        shell.kill();
    }
}

fn main() {
    let output: Output = Arc::new(Mutex::new(io::stdout()));
    let sessions: Sessions = Arc::default();
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let request = match serde_json::from_str::<Request>(&line) {
            Ok(request) => request,
            Err(error) => {
                send(
                    &output,
                    &refusal(None, None, format!("invalid request: {error}")),
                );
                continue;
            }
        };
        match request {
            Request::Hello { .. } => send(
                &output,
                &Response::Ready {
                    version: PROTOCOL_VERSION,
                    limits: None,
                },
            ),
            Request::Open {
                id,
                session,
                workspace,
                env,
                ..
            } => {
                remove(&sessions, &session);
                match Shell::start(&workspace, &env) {
                    Ok(shell) => {
                        sessions
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(session.clone(), Arc::new(Session::new(shell)));
                        send(&output, &Response::Opened { id, session });
                    }
                    Err(error) => send(
                        &output,
                        &refusal(
                            Some(id),
                            Some(session),
                            format!("cannot start bash: {error}"),
                        ),
                    ),
                }
            }
            Request::Exec {
                id,
                session,
                command,
                timeout_ms,
                ..
            } => {
                let output = Arc::clone(&output);
                let sessions = Arc::clone(&sessions);
                let timeout = timeout_ms.map_or(DEFAULT_TIMEOUT, Duration::from_millis);
                thread::spawn(move || exec(&output, &sessions, id, session, &command, timeout));
            }
            Request::Abort { id, session } => {
                remove(&sessions, &session);
                send(&output, &Response::Aborted { id, session });
            }
            Request::Close { id, session } => {
                remove(&sessions, &session);
                send(&output, &Response::Closed { id, session });
            }
            Request::Terminal {
                id,
                session,
                action: TerminalAction::Attach | TerminalAction::Poll | TerminalAction::Detach,
                ..
            } => send(
                &output,
                &refusal(
                    Some(id),
                    Some(session),
                    "terminal attachment is not available in the host test controller",
                ),
            ),
            Request::Shutdown => {
                let all: Vec<_> = sessions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .keys()
                    .cloned()
                    .collect();
                for session in all {
                    remove(&sessions, &session);
                }
                send(&output, &Response::ShutdownComplete);
                return;
            }
        }
    }
}
