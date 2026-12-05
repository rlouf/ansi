//! Fixtures shared by the protocol's tests: scratch directories, actor views
//! and a driver that runs a request transcript through the whole protocol.

use super::super::{CommandResponse, ProtocolLimits, run_with_limits};
use crate::shell::{BASH_EXECUTABLE, LaunchOptions};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

pub(super) const V1_HELLO_REQUEST: &[u8] = b"{\"type\":\"hello\",\"version\":1}\n";

pub(in crate::protocol) struct TestDirectory {
    pub(in crate::protocol) root: PathBuf,
}

impl TestDirectory {
    pub(in crate::protocol) fn create() -> Self {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let process = std::process::id();
        for suffix in 0..u16::MAX {
            let root = parent.join(format!("ansi-shell-protocol-test-{process}-{suffix}"));
            match fs::create_dir(&root) {
                Ok(()) => return Self { root },
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("could not create test directory: {error}"),
            }
        }
        panic!("could not allocate a test directory");
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let Self { root } = self;
        let _result = fs::remove_dir_all(root);
    }
}

pub(super) fn test_shell_command(
    workspace: &Path,
    actor: &Path,
    options: &LaunchOptions,
) -> io::Result<Command> {
    let mut command = if options.command.is_empty() {
        let mut bash = Command::new(BASH_EXECUTABLE);
        bash.arg("--noprofile").arg("--norc");
        bash
    } else {
        let mut direct = Command::new(&options.command[0]);
        direct.args(&options.command[1..]);
        direct
    };
    command
        .env_clear()
        .current_dir(workspace)
        .env("HOME", workspace)
        .env("HISTFILE", "/dev/null")
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("SHELL", BASH_EXECUTABLE)
        .env("TMPDIR", workspace)
        .env("ACTOR_VIEW", actor);
    if options.is_direct_pty() && !options.env.contains_key("TERM") {
        command.env("TERM", "xterm-256color");
    }
    for (key, value) in &options.env {
        command.env(key, value);
    }
    Ok(command)
}

pub(in crate::protocol) fn create_workspace(root: &Path, name: &str) -> PathBuf {
    let workspace = root.join(name);
    fs::create_dir(&workspace).unwrap();
    workspace
}

pub(in crate::protocol) fn create_actor_view(actors: &Path, name: &str) -> PathBuf {
    let actor = actors.join(name);
    fs::create_dir_all(&actor).unwrap();
    fs::write(actor.join("help"), b"help\n").unwrap();
    fs::write(actor.join("self"), format!("{name}\n")).unwrap();
    actor
}

pub(in crate::protocol) fn create_skill_index(actor: &Path) {
    let skills = actor.join("skills");
    fs::create_dir_all(&skills).unwrap();
    fs::write(skills.join("help"), b"No skills are available.\n").unwrap();
}

pub(super) fn create_actor(root: &Path, name: &str) -> PathBuf {
    let actors = root.join("actors");
    fs::create_dir_all(&actors).unwrap();
    let actor = create_actor_view(&actors, name);
    create_skill_index(&actor);
    actor
}

pub(super) async fn run_protocol_exact(
    root: &Path,
    requests: &[u8],
    limits: ProtocolLimits,
) -> Vec<CommandResponse> {
    create_actor(root, "p-42");
    let actor_root = root.join("actors");
    let (mut request_writer, request_reader) = tokio::io::duplex(64 * 1024);
    let (response_writer, mut response_reader) = tokio::io::duplex(64 * 1024);
    let protocol = run_with_limits(
        request_reader,
        response_writer,
        root.to_path_buf(),
        actor_root,
        test_shell_command,
        limits,
        |_| Ok(()),
    );
    let client = async {
        request_writer.write_all(requests).await.unwrap();
        request_writer.shutdown().await.unwrap();
        let mut output = Vec::new();
        response_reader.read_to_end(&mut output).await.unwrap();
        output
    };

    let (protocol_result, output) = tokio::join!(protocol, client);

    protocol_result.unwrap();
    let output = String::from_utf8(output).unwrap();
    let mut responses = Vec::new();
    for line in output.lines() {
        responses.push(serde_json::from_str::<CommandResponse>(line).unwrap());
    }
    responses
}

pub(super) async fn run_protocol(
    root: &Path,
    requests: &[u8],
    limits: ProtocolLimits,
) -> Vec<CommandResponse> {
    let mut transcript = V1_HELLO_REQUEST.to_vec();
    transcript.extend_from_slice(requests);
    run_protocol_exact(root, &transcript, limits).await
}

pub(super) async fn run_protocol_with_defaults(
    root: &Path,
    requests: &[u8],
) -> Vec<CommandResponse> {
    run_protocol(root, requests, ProtocolLimits::default()).await
}

pub(super) fn response<'a>(responses: &'a [CommandResponse], id: &str) -> &'a CommandResponse {
    for response in responses {
        if response.id() == Some(id) {
            return response;
        }
    }
    panic!("response {id} was not found");
}

pub(super) fn result_output(resp: &CommandResponse) -> &str {
    match resp {
        CommandResponse::Result { output, .. } => output.as_str(),
        other => panic!("expected Result, got {other:?}"),
    }
}

pub(super) fn result_exit_code(resp: &CommandResponse) -> Option<i32> {
    match resp {
        CommandResponse::Result { exit_code, .. } => *exit_code,
        other => panic!("expected Result, got {other:?}"),
    }
}

pub(super) fn response_code(resp: &CommandResponse) -> Option<super::super::ErrorCode> {
    match resp {
        CommandResponse::Error { code, .. } | CommandResponse::Result { code, .. } => *code,
        _ => None,
    }
}

pub(super) fn response_error(resp: &CommandResponse) -> Option<&str> {
    match resp {
        CommandResponse::Error { error, .. } => Some(error.as_str()),
        CommandResponse::Result { error, .. } => error.as_deref(),
        _ => None,
    }
}

pub(super) fn is_terminal_result(resp: &CommandResponse) -> bool {
    matches!(resp, CommandResponse::Result { terminal: true, .. })
}
