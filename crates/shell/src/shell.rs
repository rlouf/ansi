//! One persistent Bash per session, sandboxed in Bubblewrap and driven over a
//! pseudo-terminal with random markers, so state survives between commands
//! while each command still gets its own bounded output and exit status.

use ansi_shell_protocol::TerminalAction;
use nix::{
    errno::Errno,
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    time::timeout,
};

pub(crate) const BASH_EXECUTABLE: &str = "/bin/bash";
use crate::{
    GUEST_ACTOR_ROOT as ACTOR_ROOT, GUEST_BWRAP as BWRAP_EXECUTABLE,
    GUEST_WORKSPACE_ROOT as WORKSPACE_ROOT,
};

pub(crate) const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const SHELL_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const SHELL_BOOTSTRAP: &str = "export PS1= PS2= BASH_SILENCE_DEPRECATION_WARNING=1 TERM=xterm-256color; exec /bin/bash --noprofile --norc --noediting -i";

/// Optional per-session launch overrides passed via `Request::Open`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LaunchOptions {
    /// Non-empty launches this command directly in the session PTY instead of
    /// the default persistent Bash.
    pub(crate) command: Vec<String>,
    /// Extra environment variables applied inside the session sandbox.
    pub(crate) env: BTreeMap<String, String>,
    /// Workspace-relative paths mounted read-only over the writable workspace.
    pub(crate) read_only: Vec<String>,
    /// Whether the host negotiated an active LLM reverse proxy for this VM.
    pub(crate) llm_proxy: bool,
}

impl LaunchOptions {
    pub(crate) fn is_direct_pty(&self) -> bool {
        !self.command.is_empty()
    }
}

/// Selects whether a session runs marker-framed persistent Bash or a direct
/// interactive command attached straight to the PTY.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ShellMode {
    Bash,
    DirectPty,
}

#[cfg(test)]
pub(crate) fn sandboxed_shell_command(workspace: &Path, actor: &Path) -> io::Result<Command> {
    sandboxed_shell_command_with_options(workspace, actor, &LaunchOptions::default())
}

pub(crate) fn sandboxed_shell_command_with_options(
    workspace: &Path,
    actor: &Path,
    options: &LaunchOptions,
) -> io::Result<Command> {
    let oci_env_path = Path::new(crate::GUEST_OCI_ROOTFS).join(".ansi-oci-env");
    let oci_env = read_oci_env_file(&oci_env_path);
    let llm_proxy_socket = Path::new(crate::GUEST_LLM_PROXY_SOCKET);
    let llm_proxy = (options.llm_proxy && llm_proxy_socket.exists()).then_some(llm_proxy_socket);
    sandboxed_shell_command_for_oci_with_options(workspace, actor, &oci_env, options, llm_proxy)
}

pub(crate) fn read_oci_env_file(path: &Path) -> Vec<(String, String)> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && !key.is_empty()
            && key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            pairs.push((key.to_owned(), value.to_owned()));
        }
    }
    pairs
}

fn validate_sandbox_paths(workspace: &Path, actor: &Path) -> io::Result<()> {
    if workspace == Path::new(WORKSPACE_ROOT)
        || !workspace.starts_with(WORKSPACE_ROOT)
        || workspace
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sandbox workspace must remain beneath the guest workspace root",
        ));
    }
    if actor.parent() != Some(Path::new(ACTOR_ROOT)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sandbox actor must be a direct child of the guest actor root",
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn sandboxed_shell_command_for_oci(
    workspace: &Path,
    actor: &Path,
    oci_env: &[(String, String)],
) -> io::Result<Command> {
    sandboxed_shell_command_for_oci_with_options(
        workspace,
        actor,
        oci_env,
        &LaunchOptions::default(),
        None,
    )
}

pub(crate) fn sandboxed_shell_command_for_oci_with_options(
    workspace: &Path,
    actor: &Path,
    oci_env: &[(String, String)],
    options: &LaunchOptions,
    llm_proxy_socket: Option<&Path>,
) -> io::Result<Command> {
    validate_sandbox_paths(workspace, actor)?;
    let read_only = read_only_binds(workspace, &options.read_only)?;
    Ok(sandbox_command(
        workspace,
        actor,
        oci_env,
        options,
        llm_proxy_socket,
        &read_only,
    ))
}

/// Builds the Bubblewrap command line for paths already checked.
fn sandbox_command(
    workspace: &Path,
    actor: &Path,
    oci_env: &[(String, String)],
    options: &LaunchOptions,
    llm_proxy_socket: Option<&Path>,
    read_only: &[(PathBuf, String)],
) -> Command {
    let mut command = Command::new(BWRAP_EXECUTABLE);
    command
        .env_clear()
        .current_dir("/")
        .args([
            "--unshare-user",
            "--disable-userns",
            "--assert-userns-disabled",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-net",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--hostname",
            "agent",
            "--cap-drop",
            "ALL",
            "--die-with-parent",
            "--ro-bind",
            crate::GUEST_OCI_ROOTFS,
            "/",
            "--perms",
            "0755",
            "--size",
            "16777216",
            "--tmpfs",
            "/run",
            "--ro-bind",
            crate::GUEST_EXECUTOR_BIN,
            "/run/ansi-invoke",
            "--dir",
            "/run/bin",
            "--symlink",
            "/run/ansi-invoke",
            "/run/bin/ansi-invoke",
            "--perms",
            "1777",
            "--size",
            "1073741824",
            "--tmpfs",
            "/tmp",
            "--perms",
            "0755",
            "--size",
            "268435456",
            "--tmpfs",
            "/home",
            "--perms",
            "0700",
            "--dir",
            "/home/agent",
            "--perms",
            "0755",
            "--size",
            "2147483648",
            "--tmpfs",
            "/cache",
            "--bind",
        ])
        .arg(workspace)
        .arg("/workspace");
    for (source, destination) in read_only {
        command.arg("--ro-bind").arg(source).arg(destination);
    }
    command.arg("--bind").arg(actor).args([
        "/agent",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--clearenv",
    ]);

    let mut path_value = "/usr/local/bin:/usr/bin:/bin:/run/bin".to_owned();
    for (key, value) in oci_env {
        if key == "PATH" {
            path_value = merge_oci_path(value);
        } else {
            command.args(["--setenv", key, value]);
        }
    }

    command.args([
        "--setenv",
        "HOME",
        "/home/agent",
        "--setenv",
        "HISTFILE",
        "/dev/null",
        "--setenv",
        "PATH",
        &path_value,
        "--setenv",
        "SHELL",
        BASH_EXECUTABLE,
        "--setenv",
        "TMPDIR",
        "/tmp",
        "--setenv",
        "USER",
        "agent",
        "--setenv",
        "LOGNAME",
        "agent",
        "--setenv",
        "CARGO_TARGET_DIR",
        "/cache/cargo-target",
        "--setenv",
        "GOCACHE",
        "/cache/go-build",
        "--setenv",
        "GOMODCACHE",
        "/cache/go-mod",
        "--setenv",
        "PIP_CACHE_DIR",
        "/cache/pip",
        "--setenv",
        "UV_CACHE_DIR",
        "/cache/uv",
        "--setenv",
        "NPM_CONFIG_CACHE",
        "/cache/npm",
        "--setenv",
        "PYTHONPYCACHEPREFIX",
        "/cache/pycache",
    ]);
    if options.is_direct_pty() && !options.env.contains_key("TERM") {
        command.args(["--setenv", "TERM", "xterm-256color"]);
    }
    for (key, value) in &options.env {
        command.args(["--setenv", key, value]);
    }
    if let Some(proxy_socket) = llm_proxy_socket {
        command
            .args([
                "--ro-bind",
                crate::GUEST_EXECUTOR_BIN,
                "/run/ansi-guest-exec",
                "--bind",
            ])
            .arg(proxy_socket)
            .arg("/run/ansi-llm.sock");
    }
    let start_dir = if options.is_direct_pty() {
        "/"
    } else {
        "/workspace"
    };
    command.args(["--chdir", start_dir, "--"]);
    if llm_proxy_socket.is_some() {
        command.args([
            "/run/ansi-guest-exec",
            "--sandbox-llm-proxy",
            "/run/ansi-llm.sock",
            "--",
        ]);
    }
    if options.command.is_empty() {
        command.args([BASH_EXECUTABLE, "--noprofile", "--norc"]);
    } else {
        command.arg(&options.command[0]);
        command.args(&options.command[1..]);
    }
    command
}

/// Resolves the workspace paths a session mounts read-only to bind sources
/// and destinations. An entry ending in `/` names a directory; any other
/// names a file.
///
/// In a project (a workspace with `agents/` or `ansi.toml`) a missing entry
/// is created empty first, so the session cannot create it either. Outside
/// a project a missing entry is skipped, so running a session in a plain
/// directory leaves nothing behind. A path that is, or lies under, a
/// symbolic link is refused: a bind would follow the link.
pub(crate) fn read_only_binds(
    workspace: &Path,
    paths: &[String],
) -> io::Result<Vec<(PathBuf, String)>> {
    let project = ["agents", "ansi.toml"]
        .iter()
        .any(|name| std::fs::symlink_metadata(workspace.join(name)).is_ok());
    let mut binds = Vec::new();
    for entry in paths {
        let (path, directory) = match entry.strip_suffix('/') {
            Some(path) => (path, true),
            None => (entry.as_str(), false),
        };
        if path.is_empty()
            || path
                .split('/')
                .any(|component| component.is_empty() || component == "." || component == "..")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("read-only path {entry:?} must stay inside the workspace"),
            ));
        }
        let source = workspace.join(path);
        match std::fs::symlink_metadata(&source) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound && project => {
                create_placeholder(workspace, path, directory)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let resolved = source.canonicalize()?;
        if resolved != source {
            return Err(linked(entry));
        }
        binds.push((source, format!("/workspace/{path}")));
    }
    Ok(binds)
}

/// Creates an empty file or directory at `path` under `workspace`, and any
/// missing parent directories, one at a time and never through a link, so a
/// placeholder cannot land outside the workspace.
fn create_placeholder(workspace: &Path, path: &str, directory: bool) -> io::Result<()> {
    let components: Vec<&str> = path.split('/').collect();
    let mut current = workspace.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Err(linked(path)),
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let created = if index + 1 == components.len() && !directory {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&current)
                .map(drop)
        } else {
            std::fs::create_dir(&current)
        };
        match created {
            Ok(()) => {}
            // Another session made it first; the caller checks what is there.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn linked(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "read-only path {path:?} is a symbolic link or lies under one; \
             replace the link or remove the path from [sandbox] read_only"
        ),
    )
}

fn merge_oci_path(image_path: &str) -> String {
    let mut segments: Vec<&str> = image_path
        .split(':')
        .filter(|segment| !segment.is_empty())
        .collect();
    for required in ["/usr/local/bin", "/usr/bin", "/bin", "/run/bin"] {
        if !segments.contains(&required) {
            segments.push(required);
        }
    }
    segments.join(":")
}

#[derive(Debug)]
pub(crate) struct ShellOutput {
    pub(crate) exit_code: i32,
    pub(crate) output: Vec<u8>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ShellState {
    Running,
    Terminated,
}

pub(crate) struct PersistentShell {
    child: Child,
    terminal: crate::pty::Terminal,
    mode: ShellMode,
    token: String,
    sequence: u64,
    pending: Vec<u8>,
    state: ShellState,
    at_prompt: bool,
    prompt_count: u64,
    terminal_pending: Vec<u8>,
}

fn random_token() -> io::Result<String> {
    let mut source = File::open("/dev/urandom")?;
    let mut bytes = [0_u8; 16];
    source.read_exact(&mut bytes)?;
    let digits = b"0123456789abcdef";
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        token.push(digits[(byte >> 4) as usize] as char);
        token.push(digits[(byte & 0x0f) as usize] as char);
    }
    Ok(token)
}

fn quote_for_bash(command: &str) -> io::Result<String> {
    if command.as_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "commands cannot contain NUL bytes",
        ));
    }
    let mut quoted = String::with_capacity(command.len() + 2);
    quoted.push('\'');
    for character in command.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    Ok(quoted)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if haystack.len() < needle.len() {
        return None;
    }
    for start in 0..=haystack.len() - needle.len() {
        if &haystack[start..start + needle.len()] == needle {
            return Some(start);
        }
    }
    None
}

fn parse_marker(buffer: &[u8], prefix: &[u8]) -> io::Result<Option<(usize, usize, i32)>> {
    let Some(start) = find_bytes(buffer, prefix) else {
        return Ok(None);
    };
    let status_start = start + prefix.len();
    let Some(relative_end) = find_bytes(&buffer[status_start..], b"\x1f") else {
        return Ok(None);
    };
    let status_end = status_start + relative_end;
    let ending = if buffer.get(status_end + 1) == Some(&b'\r') {
        3
    } else {
        2
    };
    if buffer.get(status_end + ending - 1) != Some(&b'\n') {
        return Ok(None);
    }
    let status = std::str::from_utf8(&buffer[status_start..status_end])
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let status = status
        .parse::<i32>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some((start, status_end + ending, status)))
}

impl PersistentShell {
    #[cfg(test)]
    pub(crate) async fn spawn(command: Command) -> io::Result<Self> {
        Self::spawn_with_mode(command, ShellMode::Bash).await
    }

    pub(crate) async fn spawn_with_mode(mut command: Command, mode: ShellMode) -> io::Result<Self> {
        let token = random_token()?;
        let pty = nix::pty::openpty(None, None)?;
        let terminal = crate::pty::Terminal::new(pty.master)?;
        match mode {
            ShellMode::Bash => {
                command.arg("-c").arg(SHELL_BOOTSTRAP);
            }
            ShellMode::DirectPty => {
                terminal.human_mode(24, 80)?;
            }
        }
        command
            .stdin(Stdio::from(pty.slave.try_clone()?))
            .stdout(Stdio::from(pty.slave.try_clone()?))
            .stderr(Stdio::from(pty.slave.try_clone()?))
            .kill_on_drop(true);
        // SAFETY: the hook runs in the forked child before exec and calls only
        // async-signal-safe POSIX functions (setsid, ioctl, signal) with no
        // allocations.
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(|| {
                if nix::libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if nix::libc::ioctl(0, nix::libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                let _ = nix::libc::signal(nix::libc::SIGHUP, nix::libc::SIG_DFL);
                Ok(())
            });
        }
        let child = command.spawn()?;
        drop(pty.slave);
        Ok(Self {
            child,
            terminal,
            mode,
            token,
            sequence: 0,
            pending: Vec::new(),
            state: ShellState::Running,
            at_prompt: false,
            prompt_count: 0,
            terminal_pending: Vec::new(),
        })
    }

    pub(crate) async fn terminal(
        &mut self,
        action: TerminalAction,
        data: &[u8],
        rows: u16,
        columns: u16,
    ) -> io::Result<ShellOutput> {
        if data.len() > 8192 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if self.mode == ShellMode::DirectPty {
            return self.direct_terminal(action, data, rows, columns).await;
        }
        let mut output = Vec::new();
        if action == TerminalAction::Attach {
            let initial_prompts = self.prompt_count;
            let marker = format!("\\036{}:prompt\\037", self.token);
            self.execute(
                &format!("__ansi_saved_ps1=$PS1; __ansi_saved_ps2=$PS2; __ansi_saved_prompt=$(declare -p PROMPT_COMMAND 2>/dev/null || :); PS1='ansi \\w \\$ '; PROMPT_COMMAND=(\"builtin printf '{marker}'\" \"${{PROMPT_COMMAND[@]}}\")"),
                Duration::from_secs(3),
            ).await?;
            timeout(Duration::from_secs(3), async {
                while self.prompt_count == initial_prompts {
                    let _output = self.read_terminal().await?;
                }
                Ok::<(), io::Error>(())
            })
            .await
            .map_err(|_error| io::Error::other("Bash did not reach a prompt"))??;
            self.terminal.human_mode(rows, columns)?;
            self.terminal.write(b"set -o emacs\n").await?;
            timeout(Duration::from_secs(3), async {
                while self.prompt_count < initial_prompts + 2 {
                    output.extend(self.read_terminal().await?);
                }
                Ok::<(), io::Error>(())
            })
            .await
            .map_err(|_error| io::Error::other("Bash did not enable terminal editing"))??;
        }
        output.extend(self.read_terminal().await?);
        if action == TerminalAction::Detach && self.at_prompt {
            self.terminal.write(b"\x15set +o emacs +o vi; PS1=$__ansi_saved_ps1; PS2=$__ansi_saved_ps2; unset PROMPT_COMMAND; eval \"$__ansi_saved_prompt\"; unset __ansi_saved_ps1 __ansi_saved_ps2 __ansi_saved_prompt\n").await?;
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.execute(":", Duration::from_secs(3)).await?;
            self.pending.clear();
            self.terminal_pending.clear();
            self.at_prompt = false;
            return Ok(ShellOutput {
                exit_code: 0,
                output: ansi_shell_protocol::encode_bytes(&output).into_bytes(),
            });
        }
        self.terminal.resize(rows, columns)?;
        if data.contains(&b'\n') || data.contains(&b'\r') || data.contains(&3) {
            self.at_prompt = false;
        }
        self.terminal.write(data).await?;
        output.extend(self.read_terminal().await?);
        Ok(ShellOutput {
            exit_code: if action == TerminalAction::Detach {
                75
            } else {
                0
            },
            output: ansi_shell_protocol::encode_bytes(&output).into_bytes(),
        })
    }

    async fn read_terminal(&mut self) -> io::Result<Vec<u8>> {
        let mut output = std::mem::take(&mut self.pending);
        let mut bytes = [0; 8192];
        if output.is_empty() {
            match timeout(Duration::from_millis(20), self.terminal.read(&mut bytes)).await {
                Ok(Ok(0)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "attached Bash exited",
                    ));
                }
                Ok(Ok(count)) => output.extend_from_slice(&bytes[..count]),
                Ok(Err(error)) => return Err(error),
                Err(_elapsed) => {}
            }
        }
        self.terminal_pending.extend_from_slice(&output);
        let marker = format!("\x1e{}:prompt\x1f", self.token);
        output.clear();
        while let Some(start) = find_bytes(&self.terminal_pending, marker.as_bytes()) {
            output.extend_from_slice(&self.terminal_pending[..start]);
            self.terminal_pending.drain(..start + marker.len());
            self.at_prompt = true;
            self.prompt_count += 1;
        }
        let mut keep = 0;
        for size in 1..marker.len().min(self.terminal_pending.len() + 1) {
            if self.terminal_pending.ends_with(&marker.as_bytes()[..size]) {
                keep = size;
            }
        }
        let ready = self.terminal_pending.len() - keep;
        output.extend(self.terminal_pending.drain(..ready));
        Ok(output)
    }

    async fn direct_terminal(
        &mut self,
        action: TerminalAction,
        data: &[u8],
        rows: u16,
        columns: u16,
    ) -> io::Result<ShellOutput> {
        match action {
            // Attaching only resizes: the terminal has been in human mode since
            // the program started. Setting the modes again would undo any the
            // program chose and, on BSD pseudo-terminals, discard output it
            // has already written.
            TerminalAction::Attach | TerminalAction::Poll => {
                self.terminal.resize(rows, columns)?;
            }
            TerminalAction::Detach => {
                let output = self.read_direct_terminal_nonblocking().await;
                return Ok(ShellOutput {
                    exit_code: 0,
                    output: ansi_shell_protocol::encode_bytes(&output).into_bytes(),
                });
            }
        }
        if !data.is_empty() {
            self.terminal.write(data).await?;
        }
        let output = self.read_direct_terminal().await?;
        Ok(ShellOutput {
            exit_code: 0,
            output: ansi_shell_protocol::encode_bytes(&output).into_bytes(),
        })
    }

    async fn read_direct_terminal(&mut self) -> io::Result<Vec<u8>> {
        let mut bytes = [0; 8192];
        match timeout(Duration::from_millis(20), self.terminal.read(&mut bytes)).await {
            Ok(Ok(0)) => {
                let message = match self.child.try_wait() {
                    Ok(Some(status)) => format!("direct PTY process exited ({status})"),
                    _ => "direct PTY process exited".to_owned(),
                };
                self.state = ShellState::Terminated;
                Err(io::Error::new(io::ErrorKind::BrokenPipe, message))
            }
            Ok(Ok(count)) => Ok(bytes[..count].to_vec()),
            Ok(Err(error)) => Err(error),
            Err(_elapsed) => Ok(Vec::new()),
        }
    }

    async fn read_direct_terminal_nonblocking(&mut self) -> Vec<u8> {
        let mut bytes = [0; 8192];
        match timeout(Duration::from_millis(5), self.terminal.read(&mut bytes)).await {
            Ok(Ok(count)) if count > 0 => bytes[..count].to_vec(),
            _ => Vec::new(),
        }
    }

    pub(crate) fn is_direct_pty(&self) -> bool {
        self.mode == ShellMode::DirectPty
    }

    pub(crate) async fn execute(
        &mut self,
        command: &str,
        deadline: Duration,
    ) -> io::Result<ShellOutput> {
        self.execute_with_limit(command, deadline, MAX_OUTPUT_BYTES)
            .await
    }

    async fn execute_with_limit(
        &mut self,
        command: &str,
        deadline: Duration,
        output_limit: usize,
    ) -> io::Result<ShellOutput> {
        if self.mode == ShellMode::DirectPty {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "direct PTY sessions do not accept exec commands",
            ));
        }
        match self.state {
            ShellState::Running => {}
            ShellState::Terminated => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "agent Bash is no longer running",
                ));
            }
        }
        let command = quote_for_bash(command)?;
        let sequence = self.sequence;
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("command sequence exhausted"))?;
        let marker = format!("\x1e{}:{sequence}:", self.token);
        let wrapper = format!(
            "builtin eval -- {command}; builtin printf '\\036{}:{sequence}:%d\\037\\n' \"$?\"\n",
            self.token
        );
        self.terminal.agent_mode()?;
        if let Err(error) = self.terminal.write(wrapper.as_bytes()).await {
            let _termination = self.terminate().await;
            return Err(error);
        }

        match timeout(
            deadline,
            self.read_until_marker(marker.as_bytes(), output_limit),
        )
        .await
        {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(error)) => {
                let _termination = self.terminate().await;
                Err(error)
            }
            Err(_elapsed) => {
                let _termination = self.terminate().await;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "agent command timed out",
                ))
            }
        }
    }

    async fn read_until_marker(
        &mut self,
        marker: &[u8],
        output_limit: usize,
    ) -> io::Result<ShellOutput> {
        let mut output = std::mem::take(&mut self.pending);
        let marker_allowance = marker.len() + 32;
        loop {
            if let Some((start, end, exit_code)) = parse_marker(&output, marker)? {
                if start > output_limit {
                    return Err(io::Error::new(
                        io::ErrorKind::FileTooLarge,
                        "agent command exceeded the output limit",
                    ));
                }
                let pending = output.split_off(end);
                output.truncate(start);
                self.pending = pending;
                return Ok(ShellOutput { exit_code, output });
            }
            if output.len() > output_limit.saturating_add(marker_allowance) {
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "agent command exceeded the output limit",
                ));
            }
            let mut chunk = [0_u8; 8192];
            let count = self.terminal.read(&mut chunk).await?;
            if count == 0 {
                let mut message =
                    "agent Bash exited before reporting command completion".to_owned();
                if !output.is_empty() {
                    let end = output.len().min(output_limit);
                    message.push_str("\nCaptured command output:\n");
                    message.push_str(&String::from_utf8_lossy(&output[..end]));
                }
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, message));
            }
            output.extend_from_slice(&chunk[..count]);
        }
    }

    #[cfg(test)]
    fn is_terminated(&self) -> bool {
        match self.state {
            ShellState::Running => false,
            ShellState::Terminated => true,
        }
    }

    async fn terminate(&mut self) -> io::Result<()> {
        match self.state {
            ShellState::Running => {}
            ShellState::Terminated => return Ok(()),
        }
        let Some(id) = self.child.id() else {
            self.child.wait().await?;
            self.state = ShellState::Terminated;
            return Ok(());
        };
        let id =
            i32::try_from(id).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let kill_result = kill(Pid::from_raw(-id), Signal::SIGHUP);
        let kill_error = match kill_result {
            Ok(()) => None,
            Err(Errno::ESRCH) => None,
            Err(error) => Some(io::Error::from_raw_os_error(error as i32)),
        };
        let grace = Duration::from_millis(500).min(SHELL_STOP_TIMEOUT);
        let wait_result = match timeout(grace, self.wait_discarding_output()).await {
            Ok(result) => result,
            Err(_) => {
                let _ = kill(Pid::from_raw(-id), Signal::SIGTERM);
                let remaining = SHELL_STOP_TIMEOUT.saturating_sub(grace);
                match timeout(remaining, self.wait_discarding_output()).await {
                    Ok(result) => result,
                    Err(elapsed) => {
                        let _ = kill(Pid::from_raw(-id), Signal::SIGKILL);
                        let _kill = self.child.start_kill();
                        match timeout(Duration::from_secs(2), self.wait_discarding_output()).await {
                            Ok(result) => result,
                            Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, elapsed)),
                        }
                    }
                }
            }
        };
        if wait_result.is_ok() {
            self.state = ShellState::Terminated;
        }
        match (kill_error, wait_result) {
            (None, Ok(_status)) => Ok(()),
            (None, Err(error)) => Err(error),
            (Some(error), Ok(_status)) => Err(error),
            (Some(error), Err(_wait_error)) => Err(error),
        }
    }

    /// Waits for the shell to exit while reading and discarding what its
    /// terminal still holds. On BSD pseudo-terminals a process that leads the
    /// terminal's session cannot finish exiting until the output it left
    /// there has been read, so a wait that never reads would never end.
    async fn wait_discarding_output(&mut self) -> io::Result<std::process::ExitStatus> {
        let mut bytes = [0; 8192];
        loop {
            tokio::select! {
                status = self.child.wait() => return status,
                read = self.terminal.read(&mut bytes) => match read {
                    Ok(0) | Err(_) => return self.child.wait().await,
                    Ok(_count) => {}
                },
            }
        }
    }

    pub(crate) async fn shutdown(&mut self) -> io::Result<()> {
        self.terminate().await
    }
}

#[cfg(test)]
mod tests;
