use super::*;
use crate::shell::BASH_EXECUTABLE;
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

const V1_HAPPY_PATH_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":1}\n\
{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"agent\",\"command\":\"printf 42\"}\n\
{\"type\":\"close\",\"id\":\"3\",\"session\":\"agent\"}\n\
{\"type\":\"shutdown\"}\n";

const V1_UNSUPPORTED_VERSION_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":2}\n";
const V1_HELLO_REQUEST: &[u8] = b"{\"type\":\"hello\",\"version\":1}\n";
const V1_ERROR_RECOVERY_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":1}\r\n\
{\"type\":\"open\",\"id\":\"bad\",\"session\":\"../agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\r\n\
{\"type\":\"exec\",\"id\":\"missing\",\"session\":\"agent\",\"command\":\":\"}\r\n\
{\"type\":\"shutdown\"}\r\n";
const V1_ABORT_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":1}\n\
{\"type\":\"open\",\"id\":\"open\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"active\",\"session\":\"agent\",\"command\":\"sleep 30; touch active-finished\"}\n\
{\"type\":\"exec\",\"id\":\"queued\",\"session\":\"agent\",\"command\":\"touch queued-ran\"}\n\
{\"type\":\"abort\",\"id\":\"abort\",\"session\":\"agent\"}\n\
{\"type\":\"shutdown\"}\n";

struct TestDirectory {
    root: PathBuf,
}

impl TestDirectory {
    fn create() -> Self {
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

fn test_shell_command(workspace: &Path, actor: &Path) -> io::Result<Command> {
    let mut command = Command::new(BASH_EXECUTABLE);
    command
        .env_clear()
        .arg("--noprofile")
        .arg("--norc")
        .current_dir(workspace)
        .env("HOME", workspace)
        .env("HISTFILE", "/dev/null")
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("SHELL", BASH_EXECUTABLE)
        .env("TMPDIR", workspace)
        .env("ACTOR_VIEW", actor);
    Ok(command)
}

fn create_workspace(root: &Path, name: &str) -> PathBuf {
    let workspace = root.join(name);
    fs::create_dir(&workspace).unwrap();
    workspace
}

fn create_actor_view(actors: &Path, name: &str) -> PathBuf {
    let actor = actors.join(name);
    fs::create_dir_all(&actor).unwrap();
    fs::write(actor.join("help"), b"help\n").unwrap();
    fs::write(actor.join("self"), format!("{name}\n")).unwrap();
    actor
}

fn create_skill_index(actor: &Path) {
    let skills = actor.join("skills");
    fs::create_dir_all(&skills).unwrap();
    fs::write(skills.join("help"), b"No skills are available.\n").unwrap();
}

fn create_actor(root: &Path, name: &str) -> PathBuf {
    let actors = root.join("actors");
    fs::create_dir_all(&actors).unwrap();
    let actor = create_actor_view(&actors, name);
    create_skill_index(&actor);
    actor
}

async fn run_protocol_exact(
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

async fn run_protocol(
    root: &Path,
    requests: &[u8],
    limits: ProtocolLimits,
) -> Vec<CommandResponse> {
    let mut transcript = V1_HELLO_REQUEST.to_vec();
    transcript.extend_from_slice(requests);
    run_protocol_exact(root, &transcript, limits).await
}

async fn run_protocol_with_defaults(root: &Path, requests: &[u8]) -> Vec<CommandResponse> {
    run_protocol(root, requests, ProtocolLimits::default()).await
}

fn response<'a>(responses: &'a [CommandResponse], id: &str) -> &'a CommandResponse {
    for response in responses {
        if response.id.as_deref() == Some(id) {
            return response;
        }
    }
    panic!("response {id} was not found");
}

#[tokio::test]
async fn protocol_v1_happy_path_matches_the_canonical_vector() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");

    let responses =
        run_protocol_exact(root, V1_HAPPY_PATH_REQUESTS, ProtocolLimits::default()).await;
    let mut actual = Vec::new();
    for response in responses {
        actual.push(serde_json::to_value(response).unwrap());
    }
    let expected = [
        serde_json::json!({
            "type": "ready",
            "version": 1,
            "limits": {
                "max_sessions": 16,
                "max_queued_commands_per_session": 4,
                "max_request_bytes": 262144,
                "max_output_bytes": 4194304,
                "default_timeout_ms": 300000,
                "max_timeout_ms": 900000
            }
        }),
        serde_json::json!({"type": "opened", "id": "1", "session": "agent"}),
        serde_json::json!({
            "type": "result",
            "id": "2",
            "session": "agent",
            "exit_code": 0,
            "output": "42"
        }),
        serde_json::json!({"type": "closed", "id": "3", "session": "agent"}),
        serde_json::json!({"type": "shutdown_complete"}),
    ];

    assert_eq!(actual, expected);
}

#[tokio::test]
async fn protocol_v1_rejects_an_unsupported_version_with_a_stable_code() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;

    let responses = run_protocol_exact(
        root,
        V1_UNSUPPORTED_VERSION_REQUESTS,
        ProtocolLimits::default(),
    )
    .await;
    let mut actual = Vec::new();
    for response in responses {
        actual.push(serde_json::to_value(response).unwrap());
    }

    assert_eq!(
        actual,
        [serde_json::json!({
            "type": "error",
            "code": "unsupported_version",
            "error": "unsupported protocol version 2"
        })]
    );
}

#[tokio::test]
async fn protocol_v1_error_recovery_matches_the_canonical_vector() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");

    let responses =
        run_protocol_exact(root, V1_ERROR_RECOVERY_REQUESTS, ProtocolLimits::default()).await;

    assert_eq!(responses.len(), 4);
    assert_eq!(responses[0].kind, ResponseKind::Ready);
    assert_eq!(
        response(&responses, "bad").code,
        Some(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        response(&responses, "missing").code,
        Some(ErrorCode::SessionNotOpen)
    );
    assert_eq!(responses[3].kind, ResponseKind::ShutdownComplete);
}

#[tokio::test]
async fn protocol_v1_handshake_errors_are_terminal() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let missing =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";
    let repeated = b"{\"type\":\"hello\",\"version\":1}\n\
{\"type\":\"hello\",\"version\":1}\n\
{\"type\":\"open\",\"id\":\"ignored\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";
    let unknown_field = b"{\"type\":\"hello\",\"version\":1,\"extra\":true}\n";

    for requests in [
        missing.as_slice(),
        repeated.as_slice(),
        unknown_field.as_slice(),
    ] {
        let responses = run_protocol_exact(root, requests, ProtocolLimits::default()).await;
        assert_eq!(responses.last().unwrap().kind, ResponseKind::Error);
        assert_eq!(
            responses.last().unwrap().code,
            Some(ErrorCode::InvalidRequest)
        );
        for response in &responses {
            assert_ne!(response.id.as_deref(), Some("ignored"));
        }
    }
}

#[tokio::test]
async fn protocol_v1_defines_non_utf8_command_output() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"binary\",\"session\":\"agent\",\"command\":\"printf '\\\\377'\"}\n";

    let responses = run_protocol_with_defaults(root, requests).await;

    assert_eq!(response(&responses, "binary").output, "\u{fffd}");
}

#[tokio::test]
async fn protocol_v1_rejects_unknown_lifecycle_fields_without_closing() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let requests = b"{\"type\":\"open\",\"id\":\"bad\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\",\"extra\":true}\n\
{\"type\":\"open\",\"id\":\"good\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";

    let responses = run_protocol_with_defaults(root, requests).await;

    assert_eq!(responses[1].id, None);
    assert_eq!(responses[1].code, Some(ErrorCode::InvalidRequest));
    assert_eq!(response(&responses, "good").kind, ResponseKind::Opened);
}

#[tokio::test]
async fn protocol_v1_requires_an_available_actor_view() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let incomplete = root.join("actors").join("incomplete");
    fs::create_dir_all(&incomplete).unwrap();
    fs::write(incomplete.join("self"), b"incomplete\n").unwrap();
    let requests = b"{\"type\":\"open\",\"id\":\"missing-field\",\"session\":\"missing-field\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"invalid\",\"session\":\"invalid\",\"actor\":\"../p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"missing\",\"session\":\"missing\",\"actor\":\"absent\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"incomplete\",\"session\":\"incomplete\",\"actor\":\"incomplete\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"good\",\"session\":\"good\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";

    let responses = run_protocol_with_defaults(root, requests).await;

    assert_eq!(responses[1].id, None);
    assert_eq!(responses[1].code, Some(ErrorCode::InvalidRequest));
    assert_eq!(
        response(&responses, "invalid").code,
        Some(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        response(&responses, "missing").code,
        Some(ErrorCode::ActorUnavailable)
    );
    assert_eq!(
        response(&responses, "incomplete").code,
        Some(ErrorCode::ActorUnavailable)
    );
    assert_eq!(response(&responses, "good").kind, ResponseKind::Opened);
}

#[tokio::test]
async fn open_passes_the_selected_actor_view_to_the_shell() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let requests = b"{\"type\":\"open\",\"id\":\"open\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"view\",\"session\":\"agent\",\"command\":\"printf '%s' \\\"$ACTOR_VIEW\\\"\"}\n";

    let responses = run_protocol_with_defaults(root, requests).await;

    assert_eq!(
        response(&responses, "view").output,
        root.join("actors").join("p-42").to_string_lossy()
    );
}

#[tokio::test]
async fn sessions_can_select_distinct_or_shared_actor_views() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_workspace(root, "beta");
    create_workspace(root, "gamma");
    create_actor(root, "p-73");
    let requests = b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-73\",\"workspace\":\"beta\"}\n\
{\"type\":\"open\",\"id\":\"3\",\"session\":\"gamma\",\"actor\":\"p-42\",\"workspace\":\"gamma\"}\n\
{\"type\":\"exec\",\"id\":\"4\",\"session\":\"alpha\",\"command\":\"printf '%s' \\\"$ACTOR_VIEW\\\"\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"beta\",\"command\":\"printf '%s' \\\"$ACTOR_VIEW\\\"\"}\n\
{\"type\":\"exec\",\"id\":\"6\",\"session\":\"gamma\",\"command\":\"printf '%s' \\\"$ACTOR_VIEW\\\"\"}\n";

    let responses = run_protocol_with_defaults(root, requests).await;

    let p_42 = root.join("actors").join("p-42");
    let p_73 = root.join("actors").join("p-73");
    assert_eq!(response(&responses, "4").output, p_42.to_string_lossy());
    assert_eq!(response(&responses, "5").output, p_73.to_string_lossy());
    assert_eq!(response(&responses, "6").output, p_42.to_string_lossy());
}

#[tokio::test]
async fn execution_is_fenced_when_a_new_generation_has_run() {
    let root = TestDirectory::create();
    create_workspace(&root.root, "alpha");
    let responses = run_protocol_with_defaults(
        &root.root,
        br#"{"type":"open","id":"open","session":"one","actor":"p-42","workspace":"alpha"}
{"type":"exec","id":"new","session":"one","command":"printf current","generation":4}
{"type":"exec","id":"stale","session":"one","command":"touch stale","generation":3}
{"type":"exec","id":"next","session":"one","command":"test ! -e stale","generation":4}
{"type":"shutdown"}
"#,
    )
    .await;
    assert_eq!(response(&responses, "new").output.as_str(), "current");
    assert!(
        response(&responses, "stale")
            .error
            .as_deref()
            .unwrap()
            .contains("stale shell ownership")
    );
    assert_eq!(response(&responses, "next").exit_code, Some(0));
}

#[tokio::test]
async fn sessions_preserve_independent_shell_state() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    let alpha = create_workspace(root, "alpha");
    let beta = create_workspace(root, "beta");
    fs::create_dir(alpha.join("nested")).unwrap();
    let requests = b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n\
{\"type\":\"exec\",\"id\":\"3\",\"session\":\"alpha\",\"command\":\"export VALUE=alpha; cd nested\"}\n\
{\"type\":\"exec\",\"id\":\"4\",\"session\":\"beta\",\"command\":\"printf '%s\\\\n' \\\"${VALUE-unset}\\\"; pwd -P\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"alpha\",\"command\":\"printf '%s\\\\n' \\\"$VALUE\\\"; pwd -P\"}\n";

    let responses = run_protocol_with_defaults(root, requests).await;

    assert_eq!(response(&responses, "1").kind, ResponseKind::Opened);
    assert_eq!(response(&responses, "2").kind, ResponseKind::Opened);
    assert_eq!(
        response(&responses, "4").output,
        format!("unset\n{}\n", beta.display())
    );
    assert_eq!(
        response(&responses, "5").output,
        format!("alpha\n{}\n", alpha.join("nested").display())
    );
}

#[tokio::test]
async fn slow_session_does_not_block_another_session() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_workspace(root, "beta");
    let requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n\
{\"type\":\"exec\",\"id\":\"slow\",\"session\":\"alpha\",\"command\":\"sleep 0.2; printf slow\"}\n\
{\"type\":\"exec\",\"id\":\"fast\",\"session\":\"beta\",\"command\":\"printf fast\"}\n";

    let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

    let mut fast = None;
    let mut slow = None;
    for (index, response) in responses.iter().enumerate() {
        match response.id.as_deref() {
            Some("fast") => fast = Some(index),
            Some("slow") => slow = Some(index),
            Some(_) => {}
            None => {}
        }
    }
    assert!(fast.unwrap() < slow.unwrap());
}

#[tokio::test]
async fn commands_remain_ordered_within_a_session() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"alpha\",\"command\":\"sleep 0.05; printf first > ordered\"}\n\
{\"type\":\"exec\",\"id\":\"3\",\"session\":\"alpha\",\"command\":\"cat ordered\"}\n";

    let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

    assert_eq!(response(&responses, "2").exit_code, Some(0));
    assert_eq!(response(&responses, "3").output, "first");
}

#[tokio::test]
async fn terminal_failure_is_local_to_one_session() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_workspace(root, "beta");
    let requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n\
{\"type\":\"exec\",\"id\":\"3\",\"session\":\"alpha\",\"command\":\"exit\"}\n\
{\"type\":\"exec\",\"id\":\"4\",\"session\":\"beta\",\"command\":\"printf alive\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"alpha\",\"command\":\"printf impossible\"}\n";

    let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

    assert_eq!(response(&responses, "4").output, "alive");
    assert_eq!(response(&responses, "4").exit_code, Some(0));
    assert!(response(&responses, "3").terminal);
    assert_eq!(response(&responses, "3").code, None);
    assert!(response(&responses, "5").terminal);
}

#[tokio::test]
async fn abort_terminates_active_and_queued_commands_before_shutdown() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    let alpha = create_workspace(root, "alpha");

    let responses = tokio::time::timeout(
        Duration::from_secs(2),
        run_protocol_exact(root, V1_ABORT_REQUESTS, ProtocolLimits::default()),
    )
    .await
    .expect("abort did not stop the session");

    assert_eq!(responses.len(), 6);
    assert_eq!(responses[2].id.as_deref(), Some("active"));
    assert_eq!(responses[3].id.as_deref(), Some("queued"));
    assert_eq!(responses[4].id.as_deref(), Some("abort"));
    for id in ["active", "queued"] {
        let result = response(&responses, id);
        assert_eq!(result.kind, ResponseKind::Result);
        assert_eq!(result.error.as_deref(), Some("session aborted"));
        assert!(result.terminal);
    }
    assert_eq!(response(&responses, "abort").kind, ResponseKind::Aborted);
    assert_eq!(
        responses.last().unwrap().kind,
        ResponseKind::ShutdownComplete
    );
    assert!(!alpha.join("active-finished").exists());
    assert!(!alpha.join("queued-ran").exists());
}

#[tokio::test]
async fn abort_acknowledgement_allows_a_fresh_session() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_actor(root, "p-42");
    let first_requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"agent\",\"command\":\"sleep 30\"}\n\
{\"type\":\"abort\",\"id\":\"3\",\"session\":\"agent\"}\n";
    let second_requests =
        b"{\"type\":\"open\",\"id\":\"4\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"agent\",\"command\":\"printf fresh\"}\n\
{\"type\":\"shutdown\"}\n";
    let (mut request_writer, request_reader) = tokio::io::duplex(64 * 1024);
    let (response_writer, response_reader) = tokio::io::duplex(64 * 1024);
    let protocol = run(
        request_reader,
        response_writer,
        root.to_path_buf(),
        root.join("actors"),
        test_shell_command,
    );
    let client = async {
        request_writer.write_all(V1_HELLO_REQUEST).await.unwrap();
        request_writer.write_all(first_requests).await.unwrap();
        let mut response_reader = BufReader::new(response_reader);
        let mut output = String::new();
        for _index in 0..4 {
            response_reader.read_line(&mut output).await.unwrap();
        }
        request_writer.write_all(second_requests).await.unwrap();
        request_writer.shutdown().await.unwrap();
        response_reader.read_to_string(&mut output).await.unwrap();
        output
    };

    let (protocol_result, output) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(protocol, client)
    })
    .await
    .expect("abort acknowledgement did not release the workspace");

    protocol_result.unwrap();
    let mut responses = Vec::new();
    for line in output.lines() {
        responses.push(serde_json::from_str::<CommandResponse>(line).unwrap());
    }
    assert_eq!(
        response(&responses, "2").error.as_deref(),
        Some("session aborted")
    );
    assert_eq!(response(&responses, "3").kind, ResponseKind::Aborted);
    assert_eq!(response(&responses, "4").kind, ResponseKind::Opened);
    assert_eq!(response(&responses, "5").output, "fresh");
}

#[tokio::test]
async fn abort_is_distinct_from_graceful_close() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let requests =
        b"{\"type\":\"abort\",\"id\":\"missing\",\"session\":\"agent\"}\n\
{\"type\":\"open\",\"id\":\"open\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"slow\",\"session\":\"agent\",\"command\":\"sleep 0.2; printf finished\"}\n\
{\"type\":\"close\",\"id\":\"close\",\"session\":\"agent\"}\n\
{\"type\":\"abort\",\"id\":\"late\",\"session\":\"agent\"}\n\
{\"type\":\"shutdown\"}\n";

    let responses = run_protocol_with_defaults(root, requests).await;

    assert_eq!(
        response(&responses, "missing").code,
        Some(ErrorCode::SessionNotOpen)
    );
    assert_eq!(
        response(&responses, "late").code,
        Some(ErrorCode::SessionClosing)
    );
    assert_eq!(response(&responses, "slow").output, "finished");
    assert_eq!(response(&responses, "close").kind, ResponseKind::Closed);
}

#[tokio::test]
async fn abort_rejects_later_session_requests() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let requests =
        b"{\"type\":\"open\",\"id\":\"open\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"active\",\"session\":\"agent\",\"command\":\"sleep 30\"}\n\
{\"type\":\"abort\",\"id\":\"abort\",\"session\":\"agent\"}\n\
{\"type\":\"exec\",\"id\":\"exec\",\"session\":\"agent\",\"command\":\":\"}\n\
{\"type\":\"close\",\"id\":\"close\",\"session\":\"agent\"}\n\
{\"type\":\"abort\",\"id\":\"again\",\"session\":\"agent\"}\n\
{\"type\":\"shutdown\"}\n";

    let responses = tokio::time::timeout(
        Duration::from_secs(2),
        run_protocol(root, requests, ProtocolLimits::default()),
    )
    .await
    .expect("abort did not stop the session");

    for id in ["exec", "close", "again"] {
        assert_eq!(
            response(&responses, id).code,
            Some(ErrorCode::SessionClosing)
        );
    }
}

#[tokio::test]
async fn close_allows_a_clean_reopen_after_acknowledgement() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_actor(root, "p-42");
    let first_requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"agent\",\"command\":\"export VALUE=old\"}\n\
{\"type\":\"close\",\"id\":\"3\",\"session\":\"agent\"}\n";
    let second_requests = b"{\"type\":\"open\",\"id\":\"4\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"agent\",\"command\":\"printf '%s' \\\"${VALUE-unset}\\\"\"}\n\
{\"type\":\"shutdown\"}\n";
    let (mut request_writer, request_reader) = tokio::io::duplex(64 * 1024);
    let (response_writer, response_reader) = tokio::io::duplex(64 * 1024);
    let protocol = run(
        request_reader,
        response_writer,
        root.to_path_buf(),
        root.join("actors"),
        test_shell_command,
    );
    let client = async {
        request_writer.write_all(V1_HELLO_REQUEST).await.unwrap();
        request_writer.write_all(first_requests).await.unwrap();
        let mut response_reader = BufReader::new(response_reader);
        let mut output = String::new();
        for _index in 0..4 {
            response_reader.read_line(&mut output).await.unwrap();
        }
        request_writer.write_all(second_requests).await.unwrap();
        request_writer.shutdown().await.unwrap();
        response_reader.read_to_string(&mut output).await.unwrap();
        output
    };

    let (protocol_result, output) = tokio::join!(protocol, client);

    protocol_result.unwrap();
    let mut responses = Vec::new();
    for line in output.lines() {
        responses.push(serde_json::from_str::<CommandResponse>(line).unwrap());
    }

    assert_eq!(response(&responses, "3").kind, ResponseKind::Closed);
    assert_eq!(response(&responses, "4").kind, ResponseKind::Opened);
    assert_eq!(response(&responses, "5").output, "unset");
}

#[tokio::test]
async fn closing_a_slow_session_does_not_block_another_session() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_workspace(root, "beta");
    let requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n\
{\"type\":\"exec\",\"id\":\"slow\",\"session\":\"alpha\",\"command\":\"sleep 0.2; printf slow\"}\n\
{\"type\":\"close\",\"id\":\"close\",\"session\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"fast\",\"session\":\"beta\",\"command\":\"printf fast\"}\n";

    let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

    let mut fast = None;
    let mut slow = None;
    let mut close = None;
    for (index, response) in responses.iter().enumerate() {
        match response.id.as_deref() {
            Some("fast") => fast = Some(index),
            Some("slow") => slow = Some(index),
            Some("close") => close = Some(index),
            Some(_) => {}
            None => {}
        }
    }
    assert!(fast.unwrap() < slow.unwrap());
    assert!(slow.unwrap() < close.unwrap());
}

#[tokio::test]
async fn sessions_share_a_workspace_with_independent_shell_state() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let frames = [
        serde_json::json!({"type":"open","id":"1","session":"first","actor":"p-42","workspace":"alpha"}),
        serde_json::json!({"type":"open","id":"2","session":"second","actor":"p-42","workspace":"alpha"}),
        serde_json::json!({"type":"exec","id":"3","session":"first","command":"export PRIVATE=first; printf first"}),
        serde_json::json!({"type":"exec","id":"4","session":"second","command":r#"printf '%s' "${PRIVATE:-unset}""#}),
    ];
    let mut requests = String::new();
    for frame in frames {
        requests.push_str(&frame.to_string());
        requests.push('\n');
    }
    let responses = run_protocol(root, requests.as_bytes(), ProtocolLimits::default()).await;
    assert_eq!(response(&responses, "1").kind, ResponseKind::Opened);
    assert_eq!(response(&responses, "2").kind, ResponseKind::Opened);
    assert_eq!(response(&responses, "3").output, "first");
    assert_eq!(response(&responses, "4").output, "unset");
}

#[tokio::test]
async fn session_count_is_bounded() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_workspace(root, "beta");
    let requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"alias\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"3\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n";
    let limits = ProtocolLimits {
        max_sessions: 1,
        session_queue_capacity: 4,
        response_queue_capacity: 8,
        max_line_bytes: 4096,
    };

    let responses = run_protocol(root, requests, limits).await;

    assert!(
        response(&responses, "2")
            .error
            .as_ref()
            .unwrap()
            .contains("maximum")
    );
    assert_eq!(
        response(&responses, "2").code,
        Some(ErrorCode::CapacityExceeded)
    );
    assert!(
        response(&responses, "3")
            .error
            .as_ref()
            .unwrap()
            .contains("maximum")
    );
    assert_eq!(
        response(&responses, "3").code,
        Some(ErrorCode::CapacityExceeded)
    );
}

#[tokio::test]
async fn shutdown_drains_commands_that_were_already_accepted() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    let alpha = create_workspace(root, "alpha");
    let requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"alpha\",\"command\":\"sleep 0.05; touch drained\"}\n\
{\"type\":\"shutdown\"}\n";

    let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

    assert_eq!(response(&responses, "2").exit_code, Some(0));
    assert!(alpha.join("drained").is_file());
}

#[test]
fn identifiers_and_workspaces_reject_ambiguous_paths() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    let alpha = create_workspace(root, "alpha");
    symlink(&alpha, root.join("alias")).unwrap();

    assert!(SessionId::parse("agent-a").is_ok());
    assert!(SessionId::parse("").is_err());
    assert!(SessionId::parse("../agent").is_err());
    assert!(WorkspaceName::parse("alpha").is_ok());
    assert!(WorkspaceName::parse("..").is_err());
    for invalid in [
        "/alpha",
        "alpha/../beta",
        "alpha//beta",
        "./alpha",
        "alpha/",
        "a\0b",
    ] {
        assert!(WorkspaceName::parse(invalid).is_err(), "{invalid:?}");
    }
    fs::create_dir_all(root.join("nested/My project")).unwrap();
    assert!(select_workspace(root, &WorkspaceName::parse("nested/My project").unwrap()).is_ok());
    let outside = TestDirectory::create();
    symlink(outside.root.as_path(), root.join("escape")).unwrap();
    fs::create_dir(outside.root.as_path().join("child")).unwrap();
    assert!(select_workspace(root, &WorkspaceName::parse("escape/child").unwrap()).is_err());
    assert!(select_workspace(root, &WorkspaceName::parse("alpha").unwrap()).is_ok());
    assert!(select_workspace(root, &WorkspaceName::parse("alias").unwrap()).is_err());
}

#[test]
fn actors_require_complete_direct_child_views() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    let actors = root.join("actors");
    fs::create_dir(&actors).unwrap();
    let actor = create_actor_view(&actors, "p-42");
    create_skill_index(&actor);

    assert!(ActorId::parse("p-42").is_ok());
    assert!(ActorId::parse("").is_err());
    assert!(ActorId::parse("../p-42").is_err());
    assert_eq!(
        select_actor(&actors, &ActorId::parse("p-42").unwrap()).unwrap(),
        actor
    );

    let incomplete = actors.join("incomplete");
    fs::create_dir(&incomplete).unwrap();
    fs::write(incomplete.join("self"), b"incomplete\n").unwrap();
    assert!(select_actor(&actors, &ActorId::parse("incomplete").unwrap()).is_err());

    fs::write(actors.join("regular"), b"not a directory").unwrap();
    assert!(select_actor(&actors, &ActorId::parse("regular").unwrap()).is_err());

    let linked_file = actors.join("linked-file");
    fs::create_dir(&linked_file).unwrap();
    symlink(actor.join("help"), linked_file.join("help")).unwrap();
    fs::write(linked_file.join("self"), b"linked-file\n").unwrap();
    create_skill_index(&linked_file);
    assert!(select_actor(&actors, &ActorId::parse("linked-file").unwrap()).is_err());

    create_actor_view(&actors, "missing-skills");
    assert!(select_actor(&actors, &ActorId::parse("missing-skills").unwrap()).is_err());

    let regular_skills = create_actor_view(&actors, "regular-skills");
    fs::write(regular_skills.join("skills"), b"not a directory").unwrap();
    assert!(select_actor(&actors, &ActorId::parse("regular-skills").unwrap()).is_err());

    let linked_skills = create_actor_view(&actors, "linked-skills");
    symlink(actor.join("skills"), linked_skills.join("skills")).unwrap();
    assert!(select_actor(&actors, &ActorId::parse("linked-skills").unwrap()).is_err());

    let missing_skill_help = create_actor_view(&actors, "missing-skill-help");
    fs::create_dir(missing_skill_help.join("skills")).unwrap();
    assert!(select_actor(&actors, &ActorId::parse("missing-skill-help").unwrap()).is_err());

    let directory_skill_help = create_actor_view(&actors, "directory-skill-help");
    fs::create_dir(directory_skill_help.join("skills")).unwrap();
    fs::create_dir(directory_skill_help.join("skills/help")).unwrap();
    assert!(select_actor(&actors, &ActorId::parse("directory-skill-help").unwrap()).is_err());

    let linked_skill_help = create_actor_view(&actors, "linked-skill-help");
    fs::create_dir(linked_skill_help.join("skills")).unwrap();
    symlink(
        actor.join("skills/help"),
        linked_skill_help.join("skills/help"),
    )
    .unwrap();
    assert!(select_actor(&actors, &ActorId::parse("linked-skill-help").unwrap()).is_err());

    symlink(&actor, actors.join("alias")).unwrap();
    assert!(select_actor(&actors, &ActorId::parse("alias").unwrap()).is_err());
    assert!(select_actor(&actors, &ActorId::parse("missing").unwrap()).is_err());
}

#[tokio::test]
async fn malformed_and_oversized_lines_are_non_terminal() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let requests = b"{not json\n0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789\n\
{\"type\":\"open\",\"id\":\"ok\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";
    let limits = ProtocolLimits {
        max_sessions: 1,
        session_queue_capacity: 2,
        response_queue_capacity: 4,
        max_line_bytes: 128,
    };

    let responses = run_protocol(root, requests, limits).await;

    assert_eq!(responses.len(), 4);
    assert!(
        responses[1]
            .error
            .as_ref()
            .unwrap()
            .contains("invalid request")
    );
    assert_eq!(responses[1].code, Some(ErrorCode::InvalidRequest));
    assert!(
        responses[2]
            .error
            .as_ref()
            .unwrap()
            .contains("line exceeds")
    );
    assert_eq!(responses[2].code, Some(ErrorCode::InvalidRequest));
    assert_eq!(response(&responses, "ok").kind, ResponseKind::Opened);
}

#[test]
fn request_timeout_applies_defaults_and_bounds() {
    assert_eq!(
        request_timeout(None).unwrap(),
        Duration::from_millis(DEFAULT_TIMEOUT_MS)
    );
    assert_eq!(
        request_timeout(Some(MAX_TIMEOUT_MS)).unwrap(),
        Duration::from_millis(MAX_TIMEOUT_MS)
    );
    assert_eq!(
        request_timeout(Some(0)).unwrap_err(),
        "timeout_ms must be greater than zero"
    );
    assert_eq!(
        request_timeout(Some(MAX_TIMEOUT_MS + 1)).unwrap_err(),
        format!("timeout_ms cannot exceed {MAX_TIMEOUT_MS}")
    );
}
