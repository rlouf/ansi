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
use ansi_shell_protocol::{ErrorCode, Request, Response, ResponseKind};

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
    root: Option<PathBuf>,
    vms: Mutex<BTreeMap<PathBuf, SharedVm>>,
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
        let open = Request::Open {
            id: String::new(),
            session: self.incarnation.clone(),
            actor: self.actor.to_string(),
            workspace: self.workspace.to_string(),
        };
        expect(
            controller.request(open)?.wait(Duration::from_secs(15))?,
            ResponseKind::Opened,
        )?;
        self.opened = true;
        Ok(())
    }
}

fn default_share_root(directory: &Path) -> PathBuf {
    let Some(parent) = directory.parent() else {
        return PathBuf::from("/");
    };
    if parent.file_name() == Some(std::ffi::OsStr::new(".ansi-sessions"))
        && let Some(grandparent) = parent.parent()
    {
        return grandparent.to_path_buf();
    }
    parent.to_path_buf()
}

impl ShellBackend {
    #[cfg(test)]
    pub(super) fn for_test(executable: PathBuf, socket: PathBuf) -> Self {
        Self::with_root(executable, socket, Some(PathBuf::from("/")))
    }

    fn with_root(executable: PathBuf, socket: PathBuf, root: Option<PathBuf>) -> Self {
        Self {
            executable,
            root,
            vms: Mutex::new(BTreeMap::new()),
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
        let root = match std::env::var_os("ANSI_SHELL_WORKSPACE_ROOT") {
            Some(value) => {
                let root = PathBuf::from(value).canonicalize()?;
                if !root.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "ANSI_SHELL_WORKSPACE_ROOT must be a directory",
                    ));
                }
                Some(root)
            }
            None => None,
        };
        Ok(Some(Arc::new(Self::with_root(executable, socket, root))))
    }

    fn resolve_workspace(&self, directory: &Path) -> io::Result<(PathBuf, String)> {
        let directory = directory.canonicalize()?;
        let root = self
            .root
            .clone()
            .unwrap_or_else(|| default_share_root(&directory));
        let name = directory
            .strip_prefix(&root)
            .ok()
            .and_then(Path::to_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "shell workspace must be beneath the shared host root",
                )
            })?;
        Ok((root, name.to_owned()))
    }

    fn attached_session(&self, binding: &str) -> io::Result<(Arc<Controller>, Arc<Binding>)> {
        let vms = self.vms.lock().map_err(poison)?;
        if vms.is_empty() {
            return Err(io::Error::other("VM is not running"));
        }
        for vm in vms.values() {
            if let Some(session) = vm.sessions.get(binding) {
                return Ok((Arc::clone(&vm.controller), Arc::clone(session)));
            }
        }
        Err(io::Error::other("session has no running Bash"))
    }

    #[cfg(test)]
    pub(super) fn shares_controller(&self, first: (&str, &Path), second: (&str, &Path)) -> bool {
        let (one, _session) = self.session(first.0, first.1).unwrap();
        let (two, _session) = self.session(second.0, second.1).unwrap();
        Arc::ptr_eq(&one, &two)
    }

    fn session(&self, id: &str, directory: &Path) -> io::Result<(Arc<Controller>, Arc<Binding>)> {
        let (share_root, name) = self.resolve_workspace(directory)?;
        let mut vms = self.vms.lock().map_err(poison)?;
        for (existing_root, vm) in vms.iter() {
            if let Some(session) = vm.sessions.get(id) {
                if existing_root != &share_root {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a persistent shell session cannot change its mounted workspace",
                    ));
                }
                return Ok((Arc::clone(&vm.controller), Arc::clone(session)));
            }
        }
        if !vms.contains_key(&share_root) {
            let controller = Arc::new(Controller::start(
                &self.executable,
                &share_root,
                &self.socket,
            )?);
            vms.insert(
                share_root.clone(),
                SharedVm {
                    controller,
                    sessions: BTreeMap::new(),
                },
            );
        }
        let Some(vm) = vms.get_mut(&share_root) else {
            unreachable!()
        };
        let actor = id.to_owned();
        let session = Arc::new(Binding {
            ownership: ownership::Ownership::new(),
            process: Mutex::new(Session::new(actor, name)),
        });
        vm.sessions.insert(id.to_owned(), Arc::clone(&session));
        Ok((Arc::clone(&vm.controller), session))
    }

    #[cfg(test)]
    pub(super) fn retirement_check(&self, id: &str, directory: &Path) -> impl FnOnce() {
        let (controller, binding) = self.session(id, directory).unwrap();
        let incarnation = binding.process.lock().unwrap().incarnation.clone();
        move || {
            assert_ne!(binding.process.lock().unwrap().incarnation, incarnation);
            let forbidden = Request::Exec {
                id: String::new(),
                session: incarnation,
                command: "printf forbidden".to_owned(),
                timeout_ms: Some(5000),
                generation: u64::MAX,
            };
            let response = controller
                .request(forbidden)
                .unwrap()
                .wait(Duration::from_secs(5))
                .unwrap();
            assert!(response.error.is_some(), "{response:?}");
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
        let (_share_root, workspace_name) = self.resolve_workspace(directory)?;
        if workspace_name != session.workspace {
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
        let reply = controller.request(Request::Exec {
            id: String::new(),
            session: session.incarnation.clone(),
            command: command.to_owned(),
            timeout_ms: Some(timeout_ms),
            generation: generation.wire(),
        })?;
        if let Err(error) = started() {
            let response = controller
                .request(abort_request(&session.incarnation))?
                .wait(Duration::from_secs(15))?;
            expect(response, ResponseKind::Aborted)?;
            session.lost();
            return Err(error);
        }
        let mut interrupted = false;
        let response = loop {
            if abort.reason().is_some() || begin.elapsed() > timeout + Duration::from_secs(5) {
                let reason = controller
                    .request(abort_request(&session.incarnation))?
                    .wait(Duration::from_secs(15))?;
                expect(reason, ResponseKind::Aborted)?;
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
        if response.terminal {
            let error = response.error.as_deref().unwrap_or("shell terminated");
            let close = controller
                .request(Request::Close {
                    id: String::new(),
                    session: session.incarnation.clone(),
                })?
                .wait(Duration::from_secs(15))?;
            expect(close, ResponseKind::Closed)?;
            session.lost();
            return Ok(CommandOutput {
                status: -1,
                stdout: String::new(),
                stderr: format!("{error}; persistent Bash state was lost; next call starts at /"),
                timed_out: response.code == Some(ErrorCode::TimedOut),
                duration_ms: begin.elapsed().as_millis() as u64,
            });
        }
        let response = expect(response, ResponseKind::Result)?;
        let status = response.exit_code.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "shell result has no exit status",
            )
        })?;
        let stdout = response.output;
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

fn expect(response: Response, kind: ResponseKind) -> io::Result<Response> {
    if let Some(error) = response.error {
        return Err(io::Error::other(error));
    }
    if response.kind != kind {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected shell {kind:?} response"),
        ));
    }
    Ok(response)
}

fn abort_request(session: &str) -> Request {
    Request::Abort {
        id: String::new(),
        session: session.to_owned(),
    }
}

fn poison(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_mock_controller(path: &Path) {
        std::fs::write(
            path,
            r#"#!/usr/bin/env python3
import json, os, sys
for line in sys.stdin:
    frame = json.loads(line)
    kind = frame["type"]
    if kind == "hello":
        out = {"type": "ready", "version": 1}
    elif kind == "open":
        out = {"type": "opened", "id": frame["id"], "session": frame["session"]}
    elif kind == "exec":
        out = {
            "type": "result",
            "id": frame["id"],
            "session": frame["session"],
            "exit_code": 0,
            "output": os.getcwd(),
        }
    elif kind == "shutdown":
        print(json.dumps({"type": "shutdown_complete"}), flush=True)
        break
    else:
        raise RuntimeError(f"unexpected frame: {frame}")
    print(json.dumps(out), flush=True)
"#,
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    struct Active;
    impl AbortSignal for Active {
        fn reason(&self) -> Option<ansi_executor::AbortReason> {
            None
        }
    }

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

    #[test]
    fn default_root_scopes_to_parent_shares_siblings_and_delegates() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let controller = root.join("controller");
        write_mock_controller(&controller);
        let projects = root.join("projects");
        let alpha = projects.join("alpha");
        let beta = projects.join("beta");
        let child = projects.join(".ansi-sessions/session-1");
        let other = root.join("other/gamma");
        for dir in [&alpha, &beta, &child, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let backend = ShellBackend::with_root(controller, root.join("unused.sock"), None);
        let out_alpha = backend
            .run(
                "s-alpha",
                &alpha,
                "pwd",
                Duration::from_secs(5),
                &Active,
                &mut || Ok(()),
            )
            .unwrap();
        assert_eq!(PathBuf::from(out_alpha.stdout), projects);
        assert!(backend.shares_controller(("s-alpha", &alpha), ("s-beta", &beta)));
        assert!(backend.shares_controller(("s-alpha", &alpha), ("s-child", &child)));
        assert!(!backend.shares_controller(("s-alpha", &alpha), ("s-other", &other)));

        let out_other = backend
            .run(
                "s-other",
                &other,
                "pwd",
                Duration::from_secs(5),
                &Active,
                &mut || Ok(()),
            )
            .unwrap();
        assert_eq!(PathBuf::from(out_other.stdout), root.join("other"));

        let (alpha_ctrl, _) = backend.attached_session("s-alpha").unwrap();
        let (other_ctrl, _) = backend.attached_session("s-other").unwrap();
        assert!(!Arc::ptr_eq(&alpha_ctrl, &other_ctrl));

        let (_, child_binding) = backend.session("s-child", &child).unwrap();
        assert_eq!(
            child_binding.process.lock().unwrap().workspace,
            ".ansi-sessions/session-1"
        );

        let switch_error = backend
            .run(
                "s-alpha",
                &other,
                "pwd",
                Duration::from_secs(5),
                &Active,
                &mut || Ok(()),
            )
            .err()
            .expect("switching workspace root must fail");
        assert_eq!(switch_error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn explicit_workspace_root_shares_one_vm_and_rejects_outside_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let controller = root.join("controller");
        write_mock_controller(&controller);
        let allowed = root.join("allowed");
        let nested = allowed.join("team/app");
        let sibling = allowed.join("tools");
        let outside = root.join("outside");
        for dir in [&nested, &sibling, &outside] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let backend =
            ShellBackend::with_root(controller, root.join("unused.sock"), Some(allowed.clone()));
        let output = backend
            .run(
                "s-nested",
                &nested,
                "pwd",
                Duration::from_secs(5),
                &Active,
                &mut || Ok(()),
            )
            .unwrap();
        assert_eq!(PathBuf::from(output.stdout), allowed);
        assert!(backend.shares_controller(("s-nested", &nested), ("s-sibling", &sibling)));

        let error = backend
            .run(
                "s-outside",
                &outside,
                "pwd",
                Duration::from_secs(5),
                &Active,
                &mut || Ok(()),
            )
            .err()
            .expect("workspace outside explicit root must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
