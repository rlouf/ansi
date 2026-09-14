//! Connects the host to one shared VM with persistent per-session Bash shells.

mod controller;
mod ownership;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ansi_executor::{AbortSignal, CommandOutput};
use serde_json::{Value, json};

use controller::Controller;
use ownership::Event;

pub(crate) struct ShellBackend {
    executable: PathBuf,
    root: PathBuf,
    state: Mutex<Option<SharedVm>>,
    socket: PathBuf,
    ownership: Mutex<BTreeMap<String, Arc<ownership::Ownership>>>,
}

struct SharedVm {
    controller: Arc<Controller>,
    sessions: BTreeMap<String, Arc<Mutex<Session>>>,
}

struct Session {
    actor: String,
    workspace: String,
    opened: bool,
    reset: bool,
    attached: bool,
}

impl ShellBackend {
    #[cfg(test)]
    pub(super) fn for_test(executable: PathBuf, socket: PathBuf) -> Self {
        Self {
            executable,
            root: PathBuf::from("/"),
            state: Mutex::new(None),
            socket,
            ownership: Mutex::default(),
        }
    }

    pub(crate) fn from_environment(socket: PathBuf) -> io::Result<Option<Arc<Self>>> {
        let Some(executable) = std::env::var_os("ANSI_SHELL_CONTROLLER") else {
            return Ok(None);
        };
        if !cfg!(target_os = "macos") {
            return Err(io::Error::other(
                "the shell VM backend currently requires macOS",
            ));
        }
        let executable = PathBuf::from(executable).canonicalize()?;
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
            ownership: Mutex::default(),
        })))
    }

    #[cfg(test)]
    pub(super) fn shares_controller(&self, first: (&str, &Path), second: (&str, &Path)) -> bool {
        let (one, _session) = self.session(first.0, first.1).unwrap();
        let (two, _session) = self.session(second.0, second.1).unwrap();
        Arc::ptr_eq(&one, &two)
    }

    fn session(
        &self,
        id: &str,
        directory: &Path,
    ) -> io::Result<(Arc<Controller>, Arc<Mutex<Session>>)> {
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
        let session = Arc::new(Mutex::new(Session {
            actor,
            workspace: name.to_owned(),
            opened: false,
            reset: false,
            attached: false,
        }));
        state.sessions.insert(id.to_owned(), Arc::clone(&session));
        Ok((Arc::clone(&state.controller), session))
    }

    fn ownership(&self, id: &str) -> io::Result<Arc<ownership::Ownership>> {
        let mut owners = self.ownership.lock().map_err(super::services::poison)?;
        Ok(Arc::clone(
            owners
                .entry(id.into())
                .or_insert_with(|| Arc::new(ownership::Ownership::new())),
        ))
    }

    pub(super) fn attach(
        &self,
        binding: &str,
        initial: super::terminal::Frame,
        connection: &mut std::io::BufReader<std::os::unix::net::UnixStream>,
    ) -> io::Result<()> {
        let (controller, session) = {
            let state = self.state.lock().map_err(super::services::poison)?;
            let state = state
                .as_ref()
                .ok_or_else(|| io::Error::other("VM is not running"))?;
            let session = state
                .sessions
                .get(binding)
                .ok_or_else(|| io::Error::other("session has no running Bash"))?;
            (Arc::clone(&state.controller), Arc::clone(session))
        };
        let ownership = self.ownership(binding)?;
        let frontend = format!("frontend-{}", uuid::Uuid::new_v4());
        let lease = ownership.claim(&frontend)?;
        let generation = lease.generation().wire();
        let result = (|| {
            let mut session = loop {
                ownership.transition(&lease, Event::Renew)?;
                use std::os::fd::AsFd;
                let mut descriptors = [nix::poll::PollFd::new(
                    connection.get_ref().as_fd(),
                    nix::poll::PollFlags::POLLIN,
                )];
                nix::poll::poll(&mut descriptors, 0_u16).map_err(io::Error::from)?;
                if descriptors[0].revents().is_some_and(|flags| {
                    flags.intersects(nix::poll::PollFlags::POLLHUP | nix::poll::PollFlags::POLLERR)
                }) {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
                match session.try_lock() {
                    Ok(session) => break session,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        std::thread::sleep(Duration::from_millis(25))
                    }
                    Err(std::sync::TryLockError::Poisoned(error)) => {
                        return Err(super::services::poison(error));
                    }
                }
            };
            if !session.opened {
                return Err(io::Error::other(
                    "Bash has exited; run an agent command to reopen it",
                ));
            }
            let request = |action: &str,
                           frame: &super::terminal::Frame|
             -> io::Result<(Vec<u8>, bool)> {
                let response = expect(controller.request(json!({"type":"terminal", "session":binding,"action":action,"generation":generation,"data":frame.data,"rows":frame.rows,"columns":frame.columns}))?.wait(Duration::from_secs(5))?, "result")?;
                let bytes = serde_json::from_str(
                    response["output"]
                        .as_str()
                        .ok_or_else(|| io::Error::other("missing terminal output"))?,
                )
                .map_err(io::Error::other)?;
                Ok((bytes, response["exit_code"].as_i64() == Some(0)))
            };
            let action = if session.attached { "poll" } else { "attach" };
            let (data, _ready) = request(action, &initial)?;
            session.attached = true;
            ownership.transition(&lease, Event::Attached)?;
            super::terminal::send(
                connection,
                &json!({"data":data,"attached":true,"generation":generation,"frontend":frontend}),
            )?;
            loop {
                let frame = super::terminal::receive(connection)?;
                if frame.generation != Some(generation) {
                    return Err(io::Error::other("stale shell ownership generation"));
                }
                ownership.transition(&lease, Event::Renew)?;
                if frame.data.len() > 8192 || (frame.action != "poll" && frame.action != "detach") {
                    return Err(io::Error::other("invalid terminal input"));
                }
                if frame.action == "detach" {
                    ownership.transition(&lease, Event::RequestDetach)?;
                }
                let (data, ready) = request(&frame.action, &frame)?;
                if frame.action == "detach" && ready {
                    session.attached = false;
                    ownership.transition(&lease, Event::Detached)?;
                    super::terminal::send(connection, &json!({"data":data,"detached":true}))?;
                    return Ok(());
                }
                super::terminal::send(
                    connection,
                    &json!({"data":data,"detaching":frame.action == "detach"}),
                )?;
            }
        })();
        if result.is_err() {
            let _released = ownership.transition(&lease, Event::Disconnected);
        }
        result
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
        let ownership = self.ownership(id)?;
        let (mut session, generation) = loop {
            let generation = ownership.executor(abort)?;
            let session = session.lock().map_err(super::services::poison)?;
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
        let reply = controller.request(json!({"type":"exec","session":session.actor,"command":command,"generation":generation.wire(),"timeout_ms":timeout_ms}))?;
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
