//! Checks the sandbox command line, marker framing, terminal attachment and
//! shutdown of the persistent shell.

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
            let root = parent.join(format!("ansi-shell-shell-test-{process}-{suffix}"));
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
            "--ro-bind",
            "/opt/ansi-oci-rootfs",
            "/",
            "--perms",
            "0755",
            "--size",
            "16777216",
            "--tmpfs",
            "/run",
            "--ro-bind",
            "/run/agent-runtime/executor",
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
            "/usr/local/bin:/usr/bin:/bin:/run/bin",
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
            "--chdir",
            "/workspace",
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
        sandboxed_shell_command(workspace, Path::new("/run/agent-9p-mount/p-42/nested")).is_err()
    );
}

#[test]
fn bubblewrap_oci_rootfs_binds_cached_ext4_and_merges_image_env() {
    let workspace = Path::new("/run/agent-workspaces/alpha");
    let actor = Path::new("/run/agent-9p-mount/p-42");
    let oci_env = vec![
        ("CARGO_HOME".to_owned(), "/usr/local/cargo".to_owned()),
        ("RUSTUP_HOME".to_owned(), "/usr/local/rustup".to_owned()),
        (
            "PATH".to_owned(),
            "/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/run/bin"
                .to_owned(),
        ),
    ];
    let command = sandboxed_shell_command_for_oci(workspace, actor, &oci_env).unwrap();
    let args: Vec<String> = command
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    assert!(
        args.windows(3)
            .any(|w| w == ["--ro-bind", "/opt/ansi-oci-rootfs", "/"]),
        "{args:?}"
    );
    assert!(
        !args.windows(3).any(|w| w == ["--ro-bind", "/usr", "/usr"]),
        "{args:?}"
    );
    assert!(
        args.windows(3).any(|w| w
            == [
                "--ro-bind",
                "/run/agent-runtime/executor",
                "/run/ansi-invoke"
            ]),
        "{args:?}"
    );
    assert!(
        args.windows(3)
            .any(|w| w == ["--setenv", "CARGO_HOME", "/usr/local/cargo"]),
        "{args:?}"
    );
    assert!(
        args.windows(3)
            .any(|w| w == ["--setenv", "CARGO_TARGET_DIR", "/cache/cargo-target"]),
        "{args:?}"
    );
    assert!(
        args.windows(3).any(|w| {
            w[0] == "--setenv" && w[1] == "PATH" && w[2].starts_with("/usr/local/cargo/bin:")
        }),
        "{args:?}"
    );
    assert!(
        args.windows(2).any(|w| w == ["--chdir", "/workspace"]),
        "{args:?}"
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
async fn detach_does_not_feed_control_commands_to_a_program_reading_stdin() {
    let directory = TestDirectory::create();
    let mut shell = persistent_shell(&directory).await;
    shell
        .terminal(TerminalAction::Attach, &[], 24, 80)
        .await
        .unwrap();
    shell
        .terminal(
            TerminalAction::Poll,
            b"read -r ANSWER; printf 'READ:%s\\n' \"$ANSWER\"\n",
            24,
            80,
        )
        .await
        .unwrap();
    for _attempt in 0..5 {
        let result = shell
            .terminal(TerminalAction::Detach, &[], 24, 80)
            .await
            .unwrap();
        assert_eq!(result.exit_code, 75);
    }
    shell
        .terminal(TerminalAction::Poll, b"human-answer\n", 24, 80)
        .await
        .unwrap();
    for _attempt in 0..100 {
        if shell
            .terminal(TerminalAction::Detach, &[], 24, 80)
            .await
            .unwrap()
            .exit_code
            == 0
        {
            break;
        }
    }
    let result = shell
        .execute("printf '%s' \"$ANSWER\"", Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(result.output, b"human-answer");
    shell.shutdown().await.unwrap();
}

#[tokio::test]
async fn detach_waits_for_a_foreground_command_without_cancelling_it() {
    let directory = TestDirectory::create();
    let mut shell = persistent_shell(&directory).await;
    shell
        .terminal(TerminalAction::Attach, &[], 24, 80)
        .await
        .unwrap();
    shell
        .terminal(
            TerminalAction::Poll,
            b"sleep 0.4; printf FINISHED\n",
            24,
            80,
        )
        .await
        .unwrap();
    let started = std::time::Instant::now();
    loop {
        let response = shell
            .terminal(TerminalAction::Detach, &[], 24, 80)
            .await
            .unwrap();
        if response.exit_code == 0 {
            break;
        }
    }
    assert!(started.elapsed() >= Duration::from_millis(300));
    let result = shell
        .execute("printf preserved", Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(result.output, b"preserved");
    shell.shutdown().await.unwrap();
}

#[tokio::test]
async fn terminal_attachment_preserves_shell_state_and_returns_control() {
    let directory = TestDirectory::create();
    let mut shell = persistent_shell(&directory).await;
    shell
        .execute(
            "LOCAL=before; hello() { printf function; }",
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    shell
        .terminal(TerminalAction::Attach, &[], 30, 100)
        .await
        .unwrap();
    let mut transcript = Vec::new();
    let response = shell
        .terminal(
            TerminalAction::Poll,
            b"printf 'state:%s:' \"$LOCAL\"; hello; LOCAL=after; cd /tmp; printf '\\nREADY\\n'\n",
            30,
            100,
        )
        .await
        .unwrap();
    transcript.extend(
        ansi_shell_protocol::decode_bytes(std::str::from_utf8(&response.output).unwrap()).unwrap(),
    );
    for _attempt in 0..100 {
        let response = shell
            .terminal(TerminalAction::Poll, &[], 30, 100)
            .await
            .unwrap();
        transcript.extend(
            ansi_shell_protocol::decode_bytes(std::str::from_utf8(&response.output).unwrap())
                .unwrap(),
        );
        if String::from_utf8_lossy(&transcript).contains("state:before:function") {
            break;
        }
    }
    assert!(
        String::from_utf8_lossy(&transcript).contains("state:before:function"),
        "{}",
        String::from_utf8_lossy(&transcript)
    );
    for attempt in 0..100 {
        if shell
            .terminal(TerminalAction::Detach, &[], 30, 100)
            .await
            .unwrap()
            .exit_code
            == 0
        {
            break;
        }
        assert!(attempt < 99);
    }
    let result = shell
        .execute("printf '%s:' \"$LOCAL\"; pwd", Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(String::from_utf8(result.output).unwrap(), "after:/tmp\n");
    shell.shutdown().await.unwrap();
}

#[tokio::test]
async fn attaching_to_a_direct_pty_keeps_the_output_printed_before_the_attach() {
    let directory = TestDirectory::create();
    let TestDirectory { root: _, mount } = &directory;
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "printf 'EARLY\\n'; touch printed; sleep 5"])
        .current_dir(mount);
    let mut shell = PersistentShell::spawn_with_mode(command, ShellMode::DirectPty)
        .await
        .unwrap();
    wait_until_exists(&mount.join("printed")).await;

    let mut transcript = Vec::new();
    let mut action = TerminalAction::Attach;
    for _attempt in 0..100 {
        let response = shell.terminal(action, &[], 24, 80).await.unwrap();
        transcript.extend(
            ansi_shell_protocol::decode_bytes(std::str::from_utf8(&response.output).unwrap())
                .unwrap(),
        );
        if String::from_utf8_lossy(&transcript).contains("EARLY") {
            break;
        }
        action = TerminalAction::Poll;
    }

    assert_eq!(String::from_utf8_lossy(&transcript), "EARLY\r\n");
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
    let process = String::from_utf8(output)
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap()
        .parse::<u32>()
        .unwrap();

    wait_until_running(process, "sleep");
    shell.shutdown().await.unwrap();
    assert_process_exits(process);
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
    wait_until_running(process, "sleep");
    shell.shutdown().await.unwrap();
    assert_process_exits(process);
}

#[tokio::test]
async fn persistent_shell_shutdown_reaps_a_shell_whose_output_was_never_read() {
    let directory = TestDirectory::create();
    let TestDirectory { root: _, mount } = &directory;
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "printf UNREAD; touch printed; sleep 30"])
        .current_dir(mount);
    let mut shell = PersistentShell::spawn_with_mode(command, ShellMode::DirectPty)
        .await
        .unwrap();
    wait_until_exists(&mount.join("printed")).await;

    shell.shutdown().await.unwrap();
}

/// Waits until `path` exists, so a test acts only once the program it started
/// has reached the step that creates the file.
async fn wait_until_exists(path: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Waits until `process` is running `command`. Bash prints `$!` as soon as
/// it forks a background job, before the child resets bash's signal
/// handlers and execs; a hangup landing in that gap is swallowed by the
/// child's inherited handler, so a shutdown there would not show whether
/// shutdown kills a running job.
fn wait_until_running(process: u32, command: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let output = std::process::Command::new("ps")
            .args(["-o", "comm=", "-p", &process.to_string()])
            .stderr(Stdio::null())
            .output()
            .unwrap();
        if String::from_utf8_lossy(&output.stdout)
            .trim()
            .ends_with(command)
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "process {process} never ran {command}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Asserts that `process` exits, or becomes a zombie, within five seconds.
/// A signalled process takes a moment to die, and one that has died but
/// whose parent has not reaped it still answers `kill -0`; where the
/// orphan's new parent never reaps, as in some containers, it stays so.
fn assert_process_exits(process: u32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let output = std::process::Command::new("ps")
            .args(["-o", "stat=,ppid=,pgid=,comm=", "-p", &process.to_string()])
            .stderr(Stdio::null())
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&output.stdout);
        let state = state.trim();
        if state.is_empty() || state.starts_with('Z') {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "process {process} survived shutdown: {state}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn bubblewrap_direct_pty_command_and_env_replace_default_bash() {
    let workspace = Path::new("/run/agent-workspaces/alpha");
    let actor = Path::new("/run/agent-9p-mount/p-42");
    let options = LaunchOptions {
        command: vec![
            "claude".to_owned(),
            "--dangerously-skip-permissions".to_owned(),
        ],
        env: BTreeMap::from([(
            "ANTHROPIC_BASE_URL".to_owned(),
            "http://127.0.0.1:4242/anthropic".to_owned(),
        )]),
        read_only: Vec::new(),
        llm_proxy: false,
    };
    let command =
        sandboxed_shell_command_for_oci_with_options(workspace, actor, &[], &options, None)
            .expect("bwrap command");
    let args: Vec<&OsStr> = command.as_std().get_args().collect();
    let separator = args
        .iter()
        .position(|arg| *arg == OsStr::new("--"))
        .expect("-- separator");
    assert_eq!(
        &args[separator + 1..],
        [
            OsStr::new("claude"),
            OsStr::new("--dangerously-skip-permissions")
        ]
    );
    assert!(
        args.windows(2)
            .any(|window| window == [OsStr::new("--chdir"), OsStr::new("/")])
    );
    assert!(args.windows(3).any(|window| {
        window
            == [
                OsStr::new("--setenv"),
                OsStr::new("TERM"),
                OsStr::new("xterm-256color"),
            ]
    }));
    assert!(args.windows(3).any(|window| {
        window
            == [
                OsStr::new("--setenv"),
                OsStr::new("ANTHROPIC_BASE_URL"),
                OsStr::new("http://127.0.0.1:4242/anthropic"),
            ]
    }));

    // When an LLM proxy socket is available, bwrap bind-mounts it and wraps the
    // target command with `--sandbox-llm-proxy` while keeping `--unshare-net`.
    let proxied = sandboxed_shell_command_for_oci_with_options(
        workspace,
        actor,
        &[],
        &options,
        Some(Path::new("/run/agent-9p/llm.sock")),
    )
    .expect("proxied bwrap command");
    let proxied_args: Vec<&OsStr> = proxied.as_std().get_args().collect();
    assert!(proxied_args.contains(&OsStr::new("--unshare-net")));
    assert!(proxied_args.windows(3).any(|window| {
        window
            == [
                OsStr::new("--bind"),
                OsStr::new("/run/agent-9p/llm.sock"),
                OsStr::new("/run/ansi-llm.sock"),
            ]
    }));
    let sep = proxied_args
        .iter()
        .position(|arg| *arg == OsStr::new("--"))
        .expect("-- separator");
    assert_eq!(
        &proxied_args[sep + 1..],
        [
            OsStr::new("/run/ansi-guest-exec"),
            OsStr::new("--sandbox-llm-proxy"),
            OsStr::new("/run/ansi-llm.sock"),
            OsStr::new("--"),
            OsStr::new("claude"),
            OsStr::new("--dangerously-skip-permissions"),
        ]
    );
}

#[test]
fn read_only_paths_are_mounted_over_the_workspace() {
    let directory = TestDirectory::create();
    let workspace = directory.mount.canonicalize().unwrap();
    fs::create_dir(workspace.join("agents")).unwrap();
    fs::write(workspace.join("ansi.toml"), "x = 1\n").unwrap();
    let paths = ["agents/", "ansi.toml", "skills/", "notes/today.md"].map(str::to_owned);

    let binds = read_only_binds(&workspace, &paths).unwrap();

    assert_eq!(
        binds,
        [
            (workspace.join("agents"), "/workspace/agents".to_owned()),
            (
                workspace.join("ansi.toml"),
                "/workspace/ansi.toml".to_owned()
            ),
            (workspace.join("skills"), "/workspace/skills".to_owned()),
            (
                workspace.join("notes/today.md"),
                "/workspace/notes/today.md".to_owned()
            ),
        ],
        "a project's missing paths are created and protected"
    );
    assert!(workspace.join("skills").is_dir());
    assert_eq!(fs::read_dir(workspace.join("skills")).unwrap().count(), 0);
    assert!(workspace.join("notes/today.md").is_file());
    assert_eq!(fs::read(workspace.join("notes/today.md")).unwrap(), b"");
    assert_eq!(fs::read(workspace.join("ansi.toml")).unwrap(), b"x = 1\n");

    // A second session finds the placeholders and binds them as they are.
    assert_eq!(read_only_binds(&workspace, &paths).unwrap(), binds);
}

#[test]
fn read_only_paths_leave_a_plain_directory_untouched() {
    let directory = TestDirectory::create();
    let workspace = directory.mount.canonicalize().unwrap();
    fs::create_dir(workspace.join("skills")).unwrap();
    let paths = ["agents/", "skills/", "ansi.toml"].map(str::to_owned);

    let binds = read_only_binds(&workspace, &paths).unwrap();

    assert_eq!(
        binds,
        [(workspace.join("skills"), "/workspace/skills".to_owned())],
        "outside a project, only what exists is protected"
    );
    let mut names: Vec<_> = fs::read_dir(&workspace)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["skills"]);
}

#[test]
fn read_only_paths_refuse_symbolic_links_and_escapes() {
    let directory = TestDirectory::create();
    let workspace = directory.mount.canonicalize().unwrap();
    let outside = TestDirectory::create();
    fs::write(workspace.join("ansi.toml"), "").unwrap();
    fs::create_dir(workspace.join("shared")).unwrap();
    symlink(workspace.join("shared"), workspace.join("skills")).unwrap();
    symlink(workspace.join("shared"), workspace.join("linked")).unwrap();
    symlink(&outside.mount, workspace.join("away")).unwrap();
    fs::create_dir(workspace.join("shared").join("inner")).unwrap();

    for path in [
        "skills/",
        "linked/inner",
        "away/agents/",
        "away/ansi.toml",
        "../outside",
        "/etc",
        "a/./b",
        "agents//",
        "/",
    ] {
        let error = read_only_binds(&workspace, &[path.to_owned()]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{path}");
    }
    assert_eq!(
        fs::read_dir(&outside.mount).unwrap().count(),
        0,
        "no placeholder is created through a link"
    );
}

#[test]
fn bubblewrap_mounts_read_only_paths_over_the_workspace() {
    let workspace = Path::new("/run/agent-workspaces/alpha");
    let actor = Path::new("/run/agent-9p-mount/p-42");
    let read_only = [(workspace.join("agents"), "/workspace/agents".to_owned())];
    let command = sandbox_command(
        workspace,
        actor,
        &[],
        &LaunchOptions::default(),
        None,
        &read_only,
    );
    let args: Vec<&OsStr> = command.as_std().get_args().collect();
    let position = |window: [&OsStr; 3]| {
        args.windows(3)
            .position(|candidate| candidate == window)
            .unwrap_or_else(|| panic!("{window:?} in {args:?}"))
    };
    let workspace_bind = position([
        OsStr::new("--bind"),
        workspace.as_os_str(),
        OsStr::new("/workspace"),
    ]);
    let agents_bind = position([
        OsStr::new("--ro-bind"),
        OsStr::new("/run/agent-workspaces/alpha/agents"),
        OsStr::new("/workspace/agents"),
    ]);
    assert!(
        workspace_bind < agents_bind,
        "a later mount lies over an earlier one"
    );
}
