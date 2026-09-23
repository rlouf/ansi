//! Connects the host to one shared VM with persistent per-session Bash shells.

mod controller;
mod ownership;
pub(super) mod terminal;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ansi_executor::{AbortSignal, CommandOutput};
use serde_json::{Value, json};

use controller::Controller;

/// The controller executable this process was told to use, ahead of the
/// environment.
static CONTROLLER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Names the VM shell controller for every runtime this process starts.
///
/// The CLI resolves the controller once, at the process boundary, from
/// `ANSI_SHELL_CONTROLLER`; a test that starts a runtime in its own process
/// names one here instead of editing the environment. The first caller
/// wins; later calls change nothing.
pub fn configure_shell_controller(executable: impl Into<PathBuf>) {
    let _configured = CONTROLLER.set(executable.into());
}

/// The controller executable to use: the configured one, else the
/// environment's.
pub(crate) fn controller_executable() -> Option<PathBuf> {
    CONTROLLER
        .get()
        .cloned()
        .or_else(|| std::env::var_os("ANSI_SHELL_CONTROLLER").map(PathBuf::from))
}

pub(crate) struct ShellBackend {
    executable: PathBuf,
    root: PathBuf,
    state: Mutex<Option<SharedVm>>,
    socket: PathBuf,
}

struct SharedVm {
    controller: Arc<Controller>,
    sessions: BTreeMap<String, Arc<Binding>>,
}

struct Binding {
    ownership: ownership::Ownership,
    process: Mutex<Session>,
}

struct Session {
    incarnation: String,
    actor: String,
    workspace: String,
    opened: bool,
    reset: bool,
    attached: bool,
}

impl Session {
    fn new(actor: String, workspace: String) -> Self {
        Self {
            incarnation: format!("shell-{}", uuid::Uuid::new_v4()),
            actor,
            workspace,
            opened: false,
            reset: false,
            attached: false,
        }
    }

    fn lost(&mut self) {
        self.opened = false;
        self.attached = false;
        self.reset = true;
        self.incarnation = format!("shell-{}", uuid::Uuid::new_v4());
    }

    fn reconcile(
        &mut self,
        controller: &Controller,
        _generation: ownership::Generation,
    ) -> io::Result<()> {
        if self.opened {
            return Ok(());
        }
        expect(controller.request(json!({"type":"open","session":self.incarnation,"actor":self.actor,"workspace":self.workspace}))?.wait(Duration::from_secs(15))?, "opened")?;
        self.opened = true;
        Ok(())
    }
}

impl ShellBackend {
    #[cfg(test)]
    pub(super) fn for_test(executable: PathBuf, socket: PathBuf) -> Self {
        Self {
            executable,
            root: PathBuf::from("/"),
            state: Mutex::new(None),
            socket,
        }
    }

    pub(crate) fn from_environment(socket: PathBuf) -> io::Result<Option<Arc<Self>>> {
        let Some(executable) = controller_executable() else {
            return Ok(None);
        };
        if !cfg!(any(target_os = "macos", target_os = "linux")) {
            return Err(io::Error::other(
                "the shell VM backend requires macOS or Linux",
            ));
        }
        let executable = executable.canonicalize()?;
        let root = std::env::var_os("ANSI_SHELL_WORKSPACE_ROOT").unwrap_or_else(|| "/".into());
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
            socket,
        })))
    }

    #[cfg(test)]
    pub(super) fn shares_controller(&self, first: (&str, &Path), second: (&str, &Path)) -> bool {
        let (one, _session) = self.session(first.0, first.1).unwrap();
        let (two, _session) = self.session(second.0, second.1).unwrap();
        Arc::ptr_eq(&one, &two)
    }

    fn session(&self, id: &str, directory: &Path) -> io::Result<(Arc<Controller>, Arc<Binding>)> {
        let directory = directory.canonicalize()?;
        let name = directory
            .strip_prefix(&self.root)
            .ok()
            .and_then(Path::to_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "shell workspace must be beneath the shared host root",
                )
            })?;
        let mut state = self
            .state
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        if state.is_none() {
            let controller = Arc::new(Controller::start(
                &self.executable,
                &self.root,
                &self.socket,
            )?);
            *state = Some(SharedVm {
                controller,
                sessions: BTreeMap::new(),
            });
        }
        let Some(state) = state.as_mut() else {
            unreachable!()
        };
        if let Some(session) = state.sessions.get(id) {
            return Ok((Arc::clone(&state.controller), Arc::clone(session)));
        }
        let actor = id.to_owned();
        let session = Arc::new(Binding {
            ownership: ownership::Ownership::new(),
            process: Mutex::new(Session::new(actor, name.to_owned())),
        });
        state.sessions.insert(id.to_owned(), Arc::clone(&session));
        Ok((Arc::clone(&state.controller), session))
    }

    #[cfg(test)]
    pub(super) fn retirement_check(&self, id: &str, directory: &Path) -> impl FnOnce() {
        let (controller, binding) = self.session(id, directory).unwrap();
        let incarnation = binding.process.lock().unwrap().incarnation.clone();
        move || {
            assert_ne!(binding.process.lock().unwrap().incarnation, incarnation);
            let response = controller.request(json!({"type":"exec","session":incarnation,"command":"printf forbidden","generation":u64::MAX,"timeout_ms":5000})).unwrap().wait(Duration::from_secs(5)).unwrap();
            assert!(response.get("error").is_some(), "{response}");
        }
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
        let ownership = &session.ownership;
        let (mut session, generation) = loop {
            let generation = ownership.executor(abort)?;
            let session = session.process.lock().map_err(poison)?;
            if ownership.validate_executor(generation)? {
                break (session, generation);
            }
        };
        if directory
            .canonicalize()?
            .strip_prefix(&self.root)
            .ok()
            .and_then(Path::to_str)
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
        session.reconcile(&controller, generation)?;
        if abort.reason().is_some() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let begin = Instant::now();
        let reply = controller.request(json!({"type":"exec","session":session.incarnation,"command":command,"generation":generation.wire(),"timeout_ms":timeout_ms}))?;
        if let Err(error) = started() {
            let response = controller
                .request(json!({"type":"abort","session":session.incarnation}))?
                .wait(Duration::from_secs(15))?;
            expect(response, "aborted")?;
            session.lost();
            return Err(error);
        }
        let mut interrupted = false;
        let response = loop {
            if abort.reason().is_some() || begin.elapsed() > timeout + Duration::from_secs(5) {
                let reason = controller
                    .request(json!({"type":"abort","session":session.incarnation}))?
                    .wait(Duration::from_secs(15))?;
                expect(reason, "aborted")?;
                session.lost();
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
                "shell session aborted; persistent Bash state was lost; next call starts at /",
            ));
        }
        if response.get("terminal").and_then(Value::as_bool) == Some(true) {
            let error = response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("shell terminated");
            let close = controller
                .request(json!({"type":"close","session":session.incarnation}))?
                .wait(Duration::from_secs(15))?;
            expect(close, "closed")?;
            session.lost();
            return Ok(CommandOutput {
                status: -1,
                stdout: String::new(),
                stderr: format!("{error}; persistent Bash state was lost; next call starts at /"),
                timed_out: response.get("code").and_then(Value::as_str) == Some("timed_out"),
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
            "A fresh Bash session was opened at /; prior variables and working-directory state were lost.\n".to_owned()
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

fn poison(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_preserves_binding_but_retires_process_identity() {
        let mut session = Session::new("actor".into(), "workspace".into());
        session.opened = true;
        session.attached = true;
        let retired = session.incarnation.clone();
        session.lost();
        assert_ne!(session.incarnation, retired);
        assert_eq!(session.actor, "actor");
        assert_eq!(session.workspace, "workspace");
        assert!(!session.opened);
        assert!(!session.attached);
        assert!(session.reset);
    }
}
