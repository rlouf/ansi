//! Connects the host to one shared VM with persistent per-session Bash shells.

mod controller;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ansi_executor::{AbortSignal, CommandOutput};
use serde_json::{Value, json};

use controller::Controller;

const HELP: &str = "ANSI environment\n\n/workspace is your writable project. Bash starts there and preserves its working directory and variables across calls and model turns while this host is alive. /tmp is private scratch space. /self identifies this actor. Read /skills/help and /tools/help for available capabilities. No host CLI, plugin socket, or network is available in this first backend. If a command terminates the shell, its state is lost; the next call opens a fresh shell.\n";

pub(crate) struct ShellBackend {
    executable: PathBuf,
    root: PathBuf,
    state: Mutex<Option<SharedVm>>,
}

struct SharedVm {
    controller: Arc<Controller>,
    server: ansi_ninep::Server,
    _directory: tempfile::TempDir,
    sessions: BTreeMap<String, Arc<Mutex<Session>>>,
}

struct Session {
    actor: String,
    workspace: String,
    opened: bool,
    reset: bool,
}

impl ShellBackend {
    pub(crate) fn from_environment() -> io::Result<Option<Arc<Self>>> {
        let Some(executable) = std::env::var_os("ANSI_SHELL_CONTROLLER") else {
            return Ok(None);
        };
        if !cfg!(target_os = "macos") {
            return Err(io::Error::other(
                "the shell VM backend currently requires macOS",
            ));
        }
        let executable = PathBuf::from(executable).canonicalize()?;
        let root = std::env::var_os("ANSI_SHELL_WORKSPACE_ROOT").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "ANSI_SHELL_WORKSPACE_ROOT must name the shared parent of agent workspaces",
            )
        })?;
        let root = PathBuf::from(root).canonicalize()?;
        if !root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ANSI_SHELL_WORKSPACE_ROOT must be a directory",
            ));
        }
        Ok(Some(Arc::new(Self {
            executable,
            root,
            state: Mutex::new(None),
        })))
    }

    fn session(
        &self,
        id: &str,
        directory: &Path,
    ) -> io::Result<(Arc<Controller>, Arc<Mutex<Session>>)> {
        let directory = directory.canonicalize()?;
        if directory.parent() != Some(self.root.as_path()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shell workspace must be a direct child of ANSI_SHELL_WORKSPACE_ROOT",
            ));
        }
        let name = directory
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("invalid workspace name"))?;
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shell workspace name must contain 1–64 ASCII letters, digits, hyphens or underscores",
            ));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        if state.is_none() {
            let directory = tempfile::Builder::new()
                .prefix("ansi-9p-")
                .tempdir_in("/tmp")?;
            let server = ansi_ninep::Server::bind(directory.path().join("view.sock"))?;
            let controller = Arc::new(Controller::start(
                &self.executable,
                &self.root,
                server.socket(),
            )?);
            *state = Some(SharedVm {
                controller,
                server,
                _directory: directory,
                sessions: BTreeMap::new(),
            });
        }
        let Some(state) = state.as_mut() else {
            unreachable!()
        };
        if let Some(session) = state.sessions.get(id) {
            return Ok((Arc::clone(&state.controller), Arc::clone(session)));
        }
        let actor = format!("p-{}", uuid::Uuid::new_v4());
        state.server.add_actor(&actor, HELP)?;
        let session = Arc::new(Mutex::new(Session {
            actor,
            workspace: name.to_owned(),
            opened: false,
            reset: false,
        }));
        state.sessions.insert(id.to_owned(), Arc::clone(&session));
        Ok((Arc::clone(&state.controller), session))
    }

    pub(crate) fn run(
        &self,
        id: &str,
        directory: &Path,
        command: &str,
        timeout: Duration,
        abort: &dyn AbortSignal,
        started: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<CommandOutput> {
        if abort.reason().is_some() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let (controller, session) = self.session(id, directory)?;
        let mut session = session
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        if directory
            .canonicalize()?
            .file_name()
            .and_then(|name| name.to_str())
            != Some(session.workspace.as_str())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a persistent shell session cannot change its mounted workspace",
            ));
        }
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        if timeout_ms == 0 || timeout_ms > 900_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shell timeout must be between 1 and 900000 milliseconds",
            ));
        }
        if !session.opened {
            expect(controller.request(json!({"type":"open","session":session.actor,"actor":session.actor,"workspace":session.workspace}))?.wait(Duration::from_secs(15))?, "opened")?;
            session.opened = true;
            let response = controller.request(json!({"type":"exec","session":session.actor,"command":"cd /workspace","timeout_ms":5000}))?.wait(Duration::from_secs(10))?;
            expect(response, "result")?;
        }
        if abort.reason().is_some() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let begin = Instant::now();
        let reply = controller.request(json!({"type":"exec","session":session.actor,"command":command,"timeout_ms":timeout_ms}))?;
        if let Err(error) = started() {
            let response = controller
                .request(json!({"type":"abort","session":session.actor}))?
                .wait(Duration::from_secs(15))?;
            expect(response, "aborted")?;
            session.opened = false;
            session.reset = true;
            return Err(error);
        }
        let mut interrupted = false;
        let response = loop {
            if abort.reason().is_some() || begin.elapsed() > timeout + Duration::from_secs(5) {
                let reason = controller
                    .request(json!({"type":"abort","session":session.actor}))?
                    .wait(Duration::from_secs(15))?;
                expect(reason, "aborted")?;
                session.opened = false;
                session.reset = true;
                interrupted = true;
                break reply.wait(Duration::from_secs(5))?;
            }
            if let Some(response) = reply.poll(Duration::from_millis(25))? {
                break response;
            }
        };
        if interrupted {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "shell session aborted; persistent Bash state was lost; next call starts in /workspace",
            ));
        }
        if response.get("terminal").and_then(Value::as_bool) == Some(true) {
            let error = response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("shell terminated");
            let close = controller
                .request(json!({"type":"close","session":session.actor}))?
                .wait(Duration::from_secs(15))?;
            expect(close, "closed")?;
            session.opened = false;
            session.reset = true;
            return Ok(CommandOutput {
                status: -1,
                stdout: String::new(),
                stderr: format!(
                    "{error}; persistent Bash state was lost; next call starts in /workspace"
                ),
                timed_out: error.contains("timed out"),
                duration_ms: begin.elapsed().as_millis() as u64,
            });
        }
        let response = expect(response, "result")?;
        let status = response
            .get("exit_code")
            .and_then(Value::as_i64)
            .and_then(|status| i32::try_from(status).ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "shell result has no exit status",
                )
            })?;
        let stdout = response
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let stderr = if session.reset {
            "A fresh Bash session was opened in /workspace; prior variables and working-directory state were lost.\n".to_owned()
        } else {
            String::new()
        };
        session.reset = false;
        Ok(CommandOutput {
            status,
            stdout,
            stderr,
            timed_out: false,
            duration_ms: begin.elapsed().as_millis() as u64,
        })
    }
}

fn expect(response: Value, kind: &str) -> io::Result<Value> {
    if let Some(error) = response.get("error").and_then(Value::as_str) {
        return Err(io::Error::other(error.to_owned()));
    }
    if response.get("type").and_then(Value::as_str) != Some(kind) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected shell {kind} response"),
        ));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ansi_executor::AbortReason;

    struct Active;
    impl AbortSignal for Active {
        fn reason(&self) -> Option<AbortReason> {
            None
        }
    }

    struct Deadline(Instant);
    impl AbortSignal for Deadline {
        fn reason(&self) -> Option<AbortReason> {
            if self.0.elapsed() > Duration::from_millis(150) {
                Some(AbortReason::Cancelled)
            } else {
                None
            }
        }
    }

    #[test]
    #[ignore = "requires macOS, vfkit, prepared image, and the Linux guest executable"]
    fn real_vm_reuses_controller_preserves_sessions_and_recovers_from_abort() {
        let executable = PathBuf::from(
            std::env::var_os("ANSI_SHELL_CONTROLLER").expect("ANSI_SHELL_CONTROLLER"),
        );
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let a = root_path.join("alpha");
        let b = root_path.join("beta");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let backend = Arc::new(ShellBackend {
            executable,
            root: root_path,
            state: Mutex::new(None),
        });
        let run = |id: &str, directory: &Path, command: &str| {
            backend
                .run(
                    id,
                    directory,
                    command,
                    Duration::from_secs(10),
                    &Active,
                    &mut || Ok(()),
                )
                .unwrap()
        };
        let first = run(
            "first",
            &a,
            "pwd; cat /help; cat /self; cat /skills/help; export TOKEN=retained; cd /tmp; printf alpha > /workspace/proof",
        );
        assert_eq!(first.status, 0);
        assert!(first.stdout.starts_with("/workspace\n"));
        assert!(first.stdout.contains("ANSI environment"));
        assert_eq!(std::fs::read_to_string(a.join("proof")).unwrap(), "alpha");
        let next = run("first", &a, "printf '%s:' \"$TOKEN\"; pwd");
        assert_eq!(next.stdout, "retained:/tmp\n");
        let peer = run(
            "second",
            &b,
            "printf '%s:' \"${TOKEN-unset}\"; pwd; cat /self",
        );
        assert!(peer.stdout.starts_with("unset:/workspace\n"));
        assert_eq!(run("second", &b, "true").stdout, "");
        assert_ne!(run("second", &b, "printf bad > /help").status, 0);
        let (one, _session) = backend.session("first", &a).unwrap();
        let (two, _session) = backend.session("second", &b).unwrap();
        assert!(Arc::ptr_eq(&one, &two));
        drop(one);
        drop(two);

        let worker = Arc::clone(&backend);
        let workspace = a.clone();
        let slow = std::thread::spawn(move || {
            worker
                .run(
                    "first",
                    &workspace,
                    "touch /workspace/started; sleep 3; printf slow",
                    Duration::from_secs(10),
                    &Active,
                    &mut || Ok(()),
                )
                .unwrap()
        });
        let until = Instant::now() + Duration::from_secs(5);
        while !a.join("started").exists() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(20));
        }
        let begin = Instant::now();
        assert_eq!(run("second", &b, "printf fast").stdout, "fast");
        assert!(begin.elapsed() < Duration::from_secs(2));
        assert_eq!(slow.join().unwrap().stdout, "slow");

        let aborted = backend
            .run(
                "first",
                &a,
                "sleep 10; touch /workspace/should-not-exist",
                Duration::from_secs(15),
                &Deadline(Instant::now()),
                &mut || Ok(()),
            )
            .err()
            .expect("command should be interrupted");
        assert_eq!(aborted.kind(), io::ErrorKind::Interrupted);
        assert!(!a.join("should-not-exist").exists());
        let reopened = run("first", &a, "printf '%s:' \"${TOKEN-unset}\"; pwd");
        assert_eq!(reopened.stdout, "unset:/workspace\n");
        assert!(reopened.stderr.contains("state were lost"));
        assert_eq!(
            run("second", &b, "printf still-alive").stdout,
            "still-alive"
        );
        let socket = backend
            .state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .server
            .socket()
            .to_owned();
        drop(backend);
        assert!(!socket.exists());
    }
}
