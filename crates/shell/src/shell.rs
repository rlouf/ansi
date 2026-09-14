use nix::{
    errno::Errno,
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
    time::timeout,
};

pub(crate) const BASH_EXECUTABLE: &str = "/bin/bash";
use crate::{
    GUEST_ACTOR_ROOT as ACTOR_ROOT, GUEST_BWRAP as BWRAP_EXECUTABLE,
    GUEST_WORKSPACE_ROOT as WORKSPACE_ROOT,
};

pub(crate) const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const SHELL_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const SHELL_BOOTSTRAP: &str = "exec 2>&1; exec /bin/bash --noprofile --norc";

pub(crate) fn sandboxed_shell_command(workspace: &Path, actor: &Path) -> io::Result<Command> {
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
            "--new-session",
            "--ro-bind",
            "/",
            "/",
            "--perms",
            "0755",
            "--size",
            "16777216",
            "--tmpfs",
            "/run",
            "--perms",
            "1777",
            "--size",
            "268435456",
            "--tmpfs",
            "/tmp",
            "--perms",
            "0755",
            "--size",
            "67108864",
            "--tmpfs",
            "/home",
            "--perms",
            "0700",
            "--dir",
            "/home/agent",
            "--bind",
        ])
        .arg(workspace)
        .args(["/workspace", "--bind"])
        .arg(actor)
        .args([
            "/agent",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--clearenv",
            "--setenv",
            "HOME",
            "/home/agent",
            "--setenv",
            "HISTFILE",
            "/dev/null",
            "--setenv",
            "PATH",
            "/usr/local/bin:/usr/bin:/bin",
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
            "--chdir",
            "/",
            "--",
            BASH_EXECUTABLE,
            "--noprofile",
            "--norc",
        ]);
    Ok(command)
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
    input: Option<ChildStdin>,
    output: ChildStdout,
    startup_errors: Option<JoinHandle<io::Result<Vec<u8>>>>,
    token: String,
    sequence: u64,
    pending: Vec<u8>,
    state: ShellState,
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
    let Some(relative_end) = find_bytes(&buffer[status_start..], b"\x1f\n") else {
        return Ok(None);
    };
    let status_end = status_start + relative_end;
    let status = std::str::from_utf8(&buffer[status_start..status_end])
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let status = status
        .parse::<i32>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some((start, status_end + 2, status)))
}

impl PersistentShell {
    pub(crate) async fn spawn(mut command: Command) -> io::Result<Self> {
        let token = random_token()?;
        command
            .arg("-c")
            .arg(SHELL_BOOTSTRAP)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let Some(input) = child.stdin.take() else {
            child.kill().await?;
            return Err(io::Error::other("agent Bash has no stdin pipe"));
        };
        let Some(output) = child.stdout.take() else {
            child.kill().await?;
            return Err(io::Error::other("agent Bash has no stdout pipe"));
        };
        let Some(mut errors) = child.stderr.take() else {
            child.kill().await?;
            return Err(io::Error::other("agent Bash has no stderr pipe"));
        };
        let startup_errors = tokio::spawn(async move {
            let mut output = Vec::new();
            errors.read_to_end(&mut output).await?;
            Ok(output)
        });
        Ok(Self {
            child,
            input: Some(input),
            output,
            startup_errors: Some(startup_errors),
            token,
            sequence: 0,
            pending: Vec::new(),
            state: ShellState::Running,
        })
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
        let Some(input) = self.input.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "agent Bash stdin is closed",
            ));
        };
        if let Err(error) = input.write_all(wrapper.as_bytes()).await {
            let _termination = self.terminate().await;
            return Err(error);
        }
        if let Err(error) = input.flush().await {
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
            let count = self.output.read(&mut chunk).await?;
            if count == 0 {
                let errors = self.take_startup_errors().await?;
                let errors = String::from_utf8_lossy(&errors);
                let mut message = if errors.is_empty() {
                    "agent Bash exited before reporting command completion".to_string()
                } else {
                    format!("agent Bash exited: {}", errors.trim())
                };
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

    async fn take_startup_errors(&mut self) -> io::Result<Vec<u8>> {
        let Some(task) = self.startup_errors.take() else {
            return Ok(Vec::new());
        };
        match task.await {
            Ok(result) => result,
            Err(error) => Err(io::Error::other(error)),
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
            self.input.take();
            self.child.wait().await?;
            self.state = ShellState::Terminated;
            return Ok(());
        };
        let id =
            i32::try_from(id).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let kill_result = kill(Pid::from_raw(-id), Signal::SIGKILL);
        self.input.take();
        let kill_error = match kill_result {
            Ok(()) => None,
            Err(Errno::ESRCH) => None,
            Err(error) => Some(io::Error::from_raw_os_error(error as i32)),
        };
        let wait_result = match timeout(SHELL_STOP_TIMEOUT, self.child.wait()).await {
            Ok(result) => result,
            Err(elapsed) => {
                let _kill = self.child.start_kill();
                return Err(io::Error::new(io::ErrorKind::TimedOut, elapsed));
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

    pub(crate) async fn shutdown(&mut self) -> io::Result<()> {
        self.terminate().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsStr,
        fs,
        os::unix::fs::symlink,
        path::{Path, PathBuf},
    };

    struct TestDirectory {
        root: PathBuf,
        mount: PathBuf,
    }

    impl TestDirectory {
        fn create() -> Self {
            let parent = std::env::temp_dir().canonicalize().unwrap();
            let process = std::process::id();
            for suffix in 0..u16::MAX {
                let root = parent.join(format!("minimal-nfs-shell-test-{process}-{suffix}"));
                match fs::create_dir(&root) {
                    Ok(()) => {
                        let mount = root.join("mount");
                        fs::create_dir(&mount).unwrap();
                        return Self { root, mount };
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("could not create test directory: {error}"),
                }
            }
            panic!("could not allocate a test directory");
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let Self { root, mount: _ } = self;
            let _result = fs::remove_dir_all(root);
        }
    }

    async fn persistent_shell(directory: &TestDirectory) -> PersistentShell {
        let TestDirectory { root, mount } = directory;
        let mut command = Command::new(BASH_EXECUTABLE);
        command
            .arg("--noprofile")
            .arg("--norc")
            .current_dir(mount)
            .env("HISTFILE", "/dev/null")
            .env("TMPDIR", root);
        PersistentShell::spawn(command).await.unwrap()
    }

    #[test]
    fn bubblewrap_constructs_a_private_filesystem_view() {
        let workspace = Path::new("/run/agent-workspaces/alpha");
        let actor = Path::new("/run/agent-9p-mount/p-42");
        let command = sandboxed_shell_command(workspace, actor).unwrap();
        let command = command.as_std();
        let mut arguments = Vec::new();
        for argument in command.get_args() {
            arguments.push(argument);
        }

        assert_eq!(command.get_program(), OsStr::new("/usr/bin/bwrap"));
        assert_eq!(command.get_current_dir(), Some(Path::new("/")));
        assert_eq!(
            arguments,
            [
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
                "--new-session",
                "--ro-bind",
                "/",
                "/",
                "--perms",
                "0755",
                "--size",
                "16777216",
                "--tmpfs",
                "/run",
                "--perms",
                "1777",
                "--size",
                "268435456",
                "--tmpfs",
                "/tmp",
                "--perms",
                "0755",
                "--size",
                "67108864",
                "--tmpfs",
                "/home",
                "--perms",
                "0700",
                "--dir",
                "/home/agent",
                "--bind",
                "/run/agent-workspaces/alpha",
                "/workspace",
                "--bind",
                "/run/agent-9p-mount/p-42",
                "/agent",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--clearenv",
                "--setenv",
                "HOME",
                "/home/agent",
                "--setenv",
                "HISTFILE",
                "/dev/null",
                "--setenv",
                "PATH",
                "/usr/local/bin:/usr/bin:/bin",
                "--setenv",
                "SHELL",
                "/bin/bash",
                "--setenv",
                "TMPDIR",
                "/tmp",
                "--setenv",
                "USER",
                "agent",
                "--setenv",
                "LOGNAME",
                "agent",
                "--chdir",
                "/",
                "--",
                "/bin/bash",
                "--noprofile",
                "--norc",
            ]
        );
        for (_name, value) in command.get_envs() {
            assert_eq!(value, None);
        }
        assert!(sandboxed_shell_command(Path::new("/tmp/alpha"), actor).is_err());
        assert!(sandboxed_shell_command(workspace, Path::new("/tmp/p-42")).is_err());
        assert!(
            sandboxed_shell_command(workspace, Path::new("/run/agent-9p-mount/p-42/nested"))
                .is_err()
        );
    }

    #[test]
    fn bash_quoting_preserves_quotes_and_newlines() {
        let quoted = quote_for_bash("printf '%s\\n' \"a'b\"\nprintf done").unwrap();

        assert_eq!(quoted, "'printf '\\''%s\\n'\\'' \"a'\\''b\"\nprintf done'");
        assert_eq!(
            quote_for_bash("contains\0nul").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn marker_parsing_handles_incomplete_and_complete_markers() {
        let prefix = b"\x1etoken:7:";

        assert_eq!(parse_marker(b"output\x1etoken:7:", prefix).unwrap(), None);
        assert_eq!(
            parse_marker(b"output\x1etoken:7:23\x1f\nnext", prefix).unwrap(),
            Some((6, 19, 23))
        );
    }

    #[tokio::test]
    async fn persistent_shell_preserves_directory_environment_and_combined_output() {
        let directory = TestDirectory::create();
        let TestDirectory { root, mount } = &directory;
        let workspace = root.join("workspace-target");
        fs::create_dir(&workspace).unwrap();
        symlink(&workspace, mount.join("workspace")).unwrap();
        let mut shell = persistent_shell(&directory).await;

        let first = shell
            .execute(
                "cd workspace && export AGENT_VALUE=preserved",
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        let second = shell
            .execute(
                "printf 'out:%s\\n' \"$AGENT_VALUE\"; printf 'err\\n' >&2; pwd -P; false",
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        let ShellOutput {
            exit_code: first_exit_code,
            output: first_output,
        } = first;
        let ShellOutput { exit_code, output } = second;

        assert_eq!(first_exit_code, 0);
        assert!(first_output.is_empty());
        assert_eq!(exit_code, 1);
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!("out:preserved\nerr\n{}\n", workspace.display())
        );
        shell.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn persistent_shell_timeout_terminates_the_session() {
        let directory = TestDirectory::create();
        let mut shell = persistent_shell(&directory).await;

        let error = shell
            .execute("cat", Duration::from_millis(50))
            .await
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(shell.is_terminated());
        shell.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn persistent_shell_output_limit_terminates_the_session() {
        let directory = TestDirectory::create();
        let mut shell = persistent_shell(&directory).await;

        let error = shell
            .execute_with_limit("printf 123456789", Duration::from_secs(1), 8)
            .await
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert!(shell.is_terminated());
        shell.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn errexit_retains_the_diagnostic_and_completed_file_write() {
        let directory = TestDirectory::create();
        let mut shell = persistent_shell(&directory).await;
        let error = shell.execute("set -e; printf saved > proof; printf 'saved before failure\\n'; ansi_missing_test_command", Duration::from_secs(2)).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        let message = error.to_string();
        assert!(message.contains("saved before failure"), "{message}");
        assert!(
            message.contains("ansi_missing_test_command: command not found"),
            "{message}"
        );
        assert_eq!(fs::read(directory.mount.join("proof")).unwrap(), b"saved");
        assert!(shell.is_terminated());
        shell.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn persistent_shell_reports_exit_as_terminal_failure() {
        let directory = TestDirectory::create();
        let mut shell = persistent_shell(&directory).await;

        let error = shell
            .execute("exit 7", Duration::from_secs(1))
            .await
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(shell.is_terminated());
        shell.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn persistent_shell_shutdown_kills_background_processes() {
        let directory = TestDirectory::create();
        let mut shell = persistent_shell(&directory).await;

        let result = shell
            .execute("sleep 30 & printf '%s' \"$!\"", Duration::from_secs(1))
            .await
            .unwrap();
        let ShellOutput {
            exit_code: _,
            output,
        } = result;
        let process = String::from_utf8(output).unwrap().parse::<u32>().unwrap();

        shell.shutdown().await.unwrap();
        let status = std::process::Command::new("/bin/kill")
            .arg("-0")
            .arg(process.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success());
    }

    #[tokio::test]
    async fn persistent_shell_shutdown_finishes_a_cancelled_execution() {
        let directory = TestDirectory::create();
        let TestDirectory { root, mount: _ } = &directory;
        let process_file = root.join("cancelled-process");
        let mut shell = persistent_shell(&directory).await;
        let command = format!(
            "sleep 30 & printf '%s' \"$!\" > {}; wait",
            process_file.display()
        );

        let process = {
            let execution = shell.execute(&command, Duration::from_secs(30));
            tokio::pin!(execution);
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    tokio::select! {
                        result = &mut execution => panic!("command ended early: {result:?}"),
                        () = tokio::time::sleep(Duration::from_millis(10)) => {
                            match fs::read_to_string(&process_file) {
                                Ok(process) => match process.parse::<u32>() {
                                    Ok(process) => break process,
                                    Err(_error) => {}
                                },
                                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                                Err(error) => panic!("could not read background process: {error}"),
                            }
                        }
                    }
                }
            })
            .await
            .expect("background process did not start")
        };
        shell.shutdown().await.unwrap();
        let status = std::process::Command::new("/bin/kill")
            .arg("-0")
            .arg(process.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success());
    }
}
