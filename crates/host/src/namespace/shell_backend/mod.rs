//! Connects the host to one shared VM with persistent per-session Bash shells.

mod controller;
mod ownership;
pub mod terminal;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ansi_agent::{AbortSignal, CommandOutput};
use ansi_shell_protocol::{ErrorCode, Request, Response};

use crate::vm::VmLaunchConfig;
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
pub fn controller_executable() -> Option<PathBuf> {
    CONTROLLER.get().cloned().or_else(|| {
        std::env::var_os("ANSI_SHELL_CONTROLLER")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    })
}

enum LaunchMode {
    Subprocess(PathBuf),
    InProcessVm(VmLaunchConfig),
}

pub struct ShellBackend {
    mode: LaunchMode,
    root: Option<PathBuf>,
    vms: Mutex<BTreeMap<PathBuf, SharedVm>>,
    socket: PathBuf,
    llm_proxy_socket: Option<PathBuf>,
    /// Workspace paths each binding's shell mounts read-only, as last
    /// configured; a binding never configured gets the default list.
    read_only: Mutex<BTreeMap<String, Vec<String>>>,
}

/// The read-only paths of a shell whose revision never said otherwise.
fn default_read_only() -> Vec<String> {
    crate::project_config::DEFAULT_READ_ONLY_PATHS
        .map(str::to_owned)
        .to_vec()
}

struct SharedVm {
    controller: Arc<Controller>,
    sessions: BTreeMap<String, Arc<Binding>>,
}

struct Binding {
    ownership: ownership::Ownership,
    process: Mutex<Session>,
}

/// Optional command and environment overrides for opening a VM session PTY.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PtyLaunch {
    /// Executable and arguments to run directly in the session PTY instead of
    /// the default persistent Bash. Empty opens persistent Bash.
    pub command: Vec<String>,
    /// Extra environment variables injected into the session sandbox.
    pub env: BTreeMap<String, String>,
}

struct Session {
    incarnation: String,
    actor: String,
    workspace: String,
    read_only: Vec<String>,
    launch: Option<PtyLaunch>,
    opened: bool,
    reset: bool,
    attached: bool,
}

impl Session {
    fn new(actor: String, workspace: String, read_only: Vec<String>) -> Self {
        Self {
            incarnation: format!("shell-{}", uuid::Uuid::new_v4()),
            actor,
            workspace,
            read_only,
            launch: None,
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

    fn reconcile(&mut self, controller: &Controller) -> io::Result<()> {
        if self.opened {
            return Ok(());
        }
        let (command, env) = match &self.launch {
            Some(launch) => (launch.command.clone(), launch.env.clone()),
            None => (Vec::new(), BTreeMap::new()),
        };
        let open = Request::Open {
            id: String::new(),
            session: self.incarnation.clone(),
            actor: self.actor.to_string(),
            workspace: self.workspace.to_string(),
            command,
            env,
            read_only: self.read_only.clone(),
        };
        expect_opened(controller.request(open)?.wait(Duration::from_secs(15))?)?;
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
    pub fn for_test(executable: PathBuf, socket: PathBuf) -> Self {
        Self::with_mode(
            LaunchMode::Subprocess(executable),
            socket,
            None,
            Some(PathBuf::from("/")),
        )
    }

    #[cfg(test)]
    pub fn for_test_vm(config: VmLaunchConfig, socket: PathBuf) -> Self {
        Self::with_mode(
            LaunchMode::InProcessVm(config),
            socket,
            None,
            Some(PathBuf::from("/")),
        )
    }

    fn with_mode(
        mode: LaunchMode,
        socket: PathBuf,
        llm_proxy_socket: Option<PathBuf>,
        root: Option<PathBuf>,
    ) -> Self {
        Self {
            mode,
            root,
            vms: Mutex::new(BTreeMap::new()),
            socket,
            llm_proxy_socket,
            read_only: Mutex::new(BTreeMap::new()),
        }
    }

    #[cfg(test)]
    fn with_root(
        executable: PathBuf,
        socket: PathBuf,
        llm_proxy_socket: Option<PathBuf>,
        root: Option<PathBuf>,
    ) -> Self {
        Self::with_mode(
            LaunchMode::Subprocess(executable),
            socket,
            llm_proxy_socket,
            root,
        )
    }

    pub fn from_environment(
        socket: PathBuf,
        llm_proxy_socket: Option<PathBuf>,
    ) -> io::Result<Option<Arc<Self>>> {
        let mode = if let Some(executable) = controller_executable() {
            if !cfg!(any(target_os = "macos", target_os = "linux")) {
                return Err(io::Error::other(
                    "the shell VM backend requires macOS or Linux",
                ));
            }
            LaunchMode::Subprocess(executable.canonicalize()?)
        } else if let Some(config) = crate::vm::vm_launch_config() {
            if !cfg!(any(target_os = "macos", target_os = "linux")) {
                return Err(io::Error::other(
                    "the shell VM backend requires macOS or Linux",
                ));
            }
            LaunchMode::InProcessVm(config)
        } else {
            return Ok(None);
        };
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
        Ok(Some(Arc::new(Self::with_mode(
            mode,
            socket,
            llm_proxy_socket,
            root,
        ))))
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
    pub fn shares_controller(&self, first: (&str, &Path), second: (&str, &Path)) -> bool {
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
            let controller = match &self.mode {
                LaunchMode::Subprocess(executable) => Controller::start_subprocess(
                    executable,
                    &share_root,
                    &self.socket,
                    self.llm_proxy_socket.as_deref(),
                )?,
                LaunchMode::InProcessVm(config) => Controller::start_in_process(
                    config,
                    &share_root,
                    &self.socket,
                    self.llm_proxy_socket.as_deref(),
                )?,
            };
            vms.insert(
                share_root.clone(),
                SharedVm {
                    controller: Arc::new(controller),
                    sessions: BTreeMap::new(),
                },
            );
        }
        let Some(vm) = vms.get_mut(&share_root) else {
            unreachable!()
        };
        let actor = id.to_owned();
        let read_only = self
            .read_only
            .lock()
            .map_err(poison)?
            .get(id)
            .cloned()
            .unwrap_or_else(default_read_only);
        let session = Arc::new(Binding {
            ownership: ownership::Ownership::new(),
            process: Mutex::new(Session::new(actor, name, read_only)),
        });
        vm.sessions.insert(id.to_owned(), Arc::clone(&session));
        Ok((Arc::clone(&vm.controller), session))
    }

    #[cfg(test)]
    pub fn retirement_check(&self, id: &str, directory: &Path) -> impl FnOnce() {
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
            assert!(
                matches!(
                    response,
                    Response::Error { .. } | Response::Result { error: Some(_), .. }
                ),
                "{response:?}"
            );
        }
    }

    /// Opens a session PTY immediately (either persistent Bash or a direct
    /// interactive command with custom env) so a terminal can attach without a
    /// preceding `Exec` call.
    pub fn open_pty(&self, id: &str, directory: &Path, launch: PtyLaunch) -> io::Result<()> {
        let (controller, binding) = self.session(id, directory)?;
        let (_share_root, workspace_name) = self.resolve_workspace(directory)?;
        let mut session = binding.process.lock().map_err(poison)?;
        if workspace_name != session.workspace {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a persistent shell session cannot change its mounted workspace",
            ));
        }
        if session.opened {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "shell session is already open",
            ));
        }
        session.launch = Some(launch);
        session.reconcile(&controller)
    }

    /// Sets the workspace paths `id`'s shell mounts read-only.
    ///
    /// A shell already open with a different list is closed, so the next
    /// command opens one with the new mounts and says that its state was
    /// lost. A shell a terminal is attached to keeps its mounts until it
    /// next opens.
    pub fn configure_read_only(&self, id: &str, paths: &[String]) -> io::Result<()> {
        self.read_only
            .lock()
            .map_err(poison)?
            .insert(id.to_owned(), paths.to_vec());
        let Ok((controller, binding)) = self.attached_session(id) else {
            return Ok(());
        };
        let mut session = binding.process.lock().map_err(poison)?;
        if session.read_only == paths {
            return Ok(());
        }
        session.read_only = paths.to_vec();
        if !session.opened || session.attached {
            return Ok(());
        }
        let close = controller
            .request(Request::Close {
                id: String::new(),
                session: session.incarnation.clone(),
            })?
            .wait(Duration::from_secs(15));
        session.lost();
        expect_closed(close?)?;
        Ok(())
    }

    /// Gracefully closes an open VM session, freeing its slot in the controller.
    pub fn close_session(&self, id: &str) -> io::Result<()> {
        let Ok((controller, binding)) = self.attached_session(id) else {
            return Ok(());
        };
        let mut session = binding.process.lock().map_err(poison)?;
        if !session.opened {
            return Ok(());
        }
        let close = controller
            .request(Request::Close {
                id: String::new(),
                session: session.incarnation.clone(),
            })?
            .wait(Duration::from_secs(15));
        session.lost();
        expect_closed(close?)?;
        Ok(())
    }

    pub fn run(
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
        if timeout_ms == 0 || timeout_ms > 86_400_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shell timeout must be between 1 and 86400000 milliseconds",
            ));
        }
        session.reconcile(&controller)?;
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
                .wait(Duration::from_secs(15));
            session.lost();
            expect_aborted(response?)?;
            return Err(error);
        }
        let mut interrupted = false;
        let response = loop {
            if abort.reason().is_some() || begin.elapsed() > timeout + Duration::from_secs(5) {
                let reason = controller
                    .request(abort_request(&session.incarnation))?
                    .wait(Duration::from_secs(15));
                session.lost();
                expect_aborted(reason?)?;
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
        let (exit_code, output) = match response {
            Response::Result {
                terminal: true,
                error,
                code,
                ..
            } => {
                let error = error.as_deref().unwrap_or("shell terminated");
                let close = controller
                    .request(Request::Close {
                        id: String::new(),
                        session: session.incarnation.clone(),
                    })?
                    .wait(Duration::from_secs(15));
                session.lost();
                expect_closed(close?)?;
                return Ok(CommandOutput {
                    status: -1,
                    stdout: String::new(),
                    stderr: format!(
                        "{error}; persistent Bash state was lost; next call starts in /workspace"
                    ),
                    timed_out: code == Some(ErrorCode::TimedOut),
                    duration_ms: begin.elapsed().as_millis() as u64,
                });
            }
            Response::Result {
                error: Some(error), ..
            }
            | Response::Error { error, .. } => return Err(io::Error::other(error)),
            Response::Result {
                exit_code, output, ..
            } => (exit_code, output),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected shell Result response",
                ));
            }
        };
        let status = exit_code.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "shell result has no exit status",
            )
        })?;
        let stdout = output;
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

fn expect_opened(response: Response) -> io::Result<()> {
    match response {
        Response::Opened { .. } => Ok(()),
        Response::Error { error, .. }
        | Response::Result {
            error: Some(error), ..
        } => Err(io::Error::other(error)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected shell Opened response",
        )),
    }
}

fn expect_closed(response: Response) -> io::Result<()> {
    match response {
        Response::Closed { .. } => Ok(()),
        Response::Error { error, .. }
        | Response::Result {
            error: Some(error), ..
        } => Err(io::Error::other(error)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected shell Closed response",
        )),
    }
}

fn expect_aborted(response: Response) -> io::Result<()> {
    match response {
        Response::Aborted { .. } => Ok(()),
        Response::Error { error, .. }
        | Response::Result {
            error: Some(error), ..
        } => Err(io::Error::other(error)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected shell Aborted response",
        )),
    }
}

pub(super) fn expect_result(response: Response) -> io::Result<(Option<i32>, String)> {
    match response {
        Response::Result {
            error: Some(error), ..
        }
        | Response::Error { error, .. } => Err(io::Error::other(error)),
        Response::Result {
            exit_code, output, ..
        } => Ok((exit_code, output)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected shell Result response",
        )),
    }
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
mod tests;
