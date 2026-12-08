//! End-to-end checks of the protocol: request transcripts run through the
//! whole loop against real bash sessions, pinning the canonical v1 vectors.

pub(super) mod support;

use super::*;
use std::{fs, time::Duration};
use support::{
    TestDirectory, V1_HELLO_REQUEST, create_actor, create_workspace, is_terminal_result, response,
    response_code, response_error, result_exit_code, result_output, run_protocol,
    run_protocol_exact, run_protocol_with_defaults, test_shell_command,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};

const V1_HAPPY_PATH_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":1}\n\
{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"agent\",\"command\":\"printf 42\"}\n\
{\"type\":\"close\",\"id\":\"3\",\"session\":\"agent\"}\n\
{\"type\":\"shutdown\"}\n";

const V1_UNSUPPORTED_VERSION_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":2}\n";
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
                "max_timeout_ms": 86400000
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
    assert!(matches!(responses[0], CommandResponse::Ready { .. }));
    assert_eq!(
        response_code(response(&responses, "bad")),
        Some(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        response_code(response(&responses, "missing")),
        Some(ErrorCode::SessionNotOpen)
    );
    assert!(matches!(responses[3], CommandResponse::ShutdownComplete));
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
        assert!(matches!(
            responses.last().unwrap(),
            CommandResponse::Error {
                code: Some(ErrorCode::InvalidRequest),
                ..
            }
        ));
        for response in &responses {
            assert_ne!(response.id(), Some("ignored"));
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

    assert_eq!(result_output(response(&responses, "binary")), "\u{fffd}");
}

#[tokio::test]
async fn protocol_v1_rejects_unknown_lifecycle_fields_without_closing() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    let requests = b"{\"type\":\"open\",\"id\":\"bad\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\",\"extra\":true}\n\
{\"type\":\"open\",\"id\":\"good\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";

    let responses = run_protocol_with_defaults(root, requests).await;

    assert_eq!(responses[1].id(), None);
    assert_eq!(
        response_code(&responses[1]),
        Some(ErrorCode::InvalidRequest)
    );
    assert!(matches!(
        response(&responses, "good"),
        CommandResponse::Opened { .. }
    ));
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

    assert_eq!(responses[1].id(), None);
    assert_eq!(
        response_code(&responses[1]),
        Some(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        response_code(response(&responses, "invalid")),
        Some(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        response_code(response(&responses, "missing")),
        Some(ErrorCode::ActorUnavailable)
    );
    assert_eq!(
        response_code(response(&responses, "incomplete")),
        Some(ErrorCode::ActorUnavailable)
    );
    assert!(matches!(
        response(&responses, "good"),
        CommandResponse::Opened { .. }
    ));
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
        result_output(response(&responses, "view")),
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
    assert_eq!(
        result_output(response(&responses, "4")),
        p_42.to_string_lossy()
    );
    assert_eq!(
        result_output(response(&responses, "5")),
        p_73.to_string_lossy()
    );
    assert_eq!(
        result_output(response(&responses, "6")),
        p_42.to_string_lossy()
    );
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
    assert_eq!(result_output(response(&responses, "new")), "current");
    assert!(
        response_error(response(&responses, "stale"))
            .unwrap()
            .contains("stale shell ownership")
    );
    assert_eq!(result_exit_code(response(&responses, "next")), Some(0));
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

    assert!(matches!(
        response(&responses, "1"),
        CommandResponse::Opened { .. }
    ));
    assert!(matches!(
        response(&responses, "2"),
        CommandResponse::Opened { .. }
    ));
    assert_eq!(
        result_output(response(&responses, "4")),
        format!("unset\n{}\n", beta.display())
    );
    assert_eq!(
        result_output(response(&responses, "5")),
        format!("alpha\n{}\n", alpha.join("nested").display())
    );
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

    assert_eq!(result_exit_code(response(&responses, "2")), Some(0));
    assert_eq!(result_output(response(&responses, "3")), "first");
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

    assert_eq!(result_output(response(&responses, "4")), "alive");
    assert_eq!(result_exit_code(response(&responses, "4")), Some(0));
    assert!(is_terminal_result(response(&responses, "3")));
    assert_eq!(response_code(response(&responses, "3")), None);
    assert!(is_terminal_result(response(&responses, "5")));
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
    assert_eq!(responses[2].id(), Some("active"));
    assert_eq!(responses[3].id(), Some("queued"));
    assert_eq!(responses[4].id(), Some("abort"));
    for id in ["active", "queued"] {
        let result = response(&responses, id);
        assert!(is_terminal_result(result));
        assert_eq!(response_error(result), Some("session aborted"));
    }
    assert!(matches!(
        response(&responses, "abort"),
        CommandResponse::Aborted { .. }
    ));
    assert!(matches!(
        responses.last().unwrap(),
        CommandResponse::ShutdownComplete
    ));
    assert!(!alpha.join("active-finished").exists());
    assert!(!alpha.join("queued-ran").exists());
}

async fn reopen_after_ack(first_requests: &[u8], second_requests: &[u8]) -> Vec<CommandResponse> {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_actor(root, "p-42");
    let (mut request_writer, request_reader) = tokio::io::duplex(64 * 1024);
    let (response_writer, response_reader) = tokio::io::duplex(64 * 1024);
    let protocol = run_with_limits(
        request_reader,
        response_writer,
        root.to_path_buf(),
        root.join("actors"),
        test_shell_command,
        ProtocolLimits::default(),
        |_| Ok(()),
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
    .expect("acknowledgement did not release the workspace");

    protocol_result.unwrap();
    let mut responses = Vec::new();
    for line in output.lines() {
        responses.push(serde_json::from_str::<CommandResponse>(line).unwrap());
    }
    responses
}

#[tokio::test]
async fn abort_acknowledgement_allows_a_fresh_session() {
    let first_requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"agent\",\"command\":\"sleep 30\"}\n\
{\"type\":\"abort\",\"id\":\"3\",\"session\":\"agent\"}\n";
    let second_requests =
        b"{\"type\":\"open\",\"id\":\"4\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"agent\",\"command\":\"printf fresh\"}\n\
{\"type\":\"shutdown\"}\n";
    let responses = reopen_after_ack(first_requests, second_requests).await;
    assert_eq!(
        response_error(response(&responses, "2")),
        Some("session aborted")
    );
    assert!(matches!(
        response(&responses, "3"),
        CommandResponse::Aborted { .. }
    ));
    assert!(matches!(
        response(&responses, "4"),
        CommandResponse::Opened { .. }
    ));
    assert_eq!(result_output(response(&responses, "5")), "fresh");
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
        response_code(response(&responses, "missing")),
        Some(ErrorCode::SessionNotOpen)
    );
    assert_eq!(
        response_code(response(&responses, "late")),
        Some(ErrorCode::SessionClosing)
    );
    assert_eq!(result_output(response(&responses, "slow")), "finished");
    assert!(matches!(
        response(&responses, "close"),
        CommandResponse::Closed { .. }
    ));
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
            response_code(response(&responses, id)),
            Some(ErrorCode::SessionClosing)
        );
    }
}

#[tokio::test]
async fn close_allows_a_clean_reopen_after_acknowledgement() {
    let first_requests =
        b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"agent\",\"command\":\"export VALUE=old\"}\n\
{\"type\":\"close\",\"id\":\"3\",\"session\":\"agent\"}\n";
    let second_requests = b"{\"type\":\"open\",\"id\":\"4\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"agent\",\"command\":\"printf '%s' \\\"${VALUE-unset}\\\"\"}\n\
{\"type\":\"shutdown\"}\n";
    let responses = reopen_after_ack(first_requests, second_requests).await;
    assert!(matches!(
        response(&responses, "3"),
        CommandResponse::Closed { .. }
    ));
    assert!(matches!(
        response(&responses, "4"),
        CommandResponse::Opened { .. }
    ));
    assert_eq!(result_output(response(&responses, "5")), "unset");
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
{\"type\":\"exec\",\"id\":\"before\",\"session\":\"beta\",\"command\":\"printf before\"}\n\
{\"type\":\"close\",\"id\":\"close\",\"session\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"fast\",\"session\":\"beta\",\"command\":\"printf fast\"}\n";

    let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

    let position = |id| {
        responses
            .iter()
            .position(|reply| reply.id() == Some(id))
            .unwrap()
    };
    assert_eq!(result_output(response(&responses, "before")), "before");
    assert_eq!(result_output(response(&responses, "fast")), "fast");
    assert!(position("before") < position("slow"));
    assert!(position("fast") < position("slow"));
    assert!(position("slow") < position("close"));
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
    assert!(matches!(
        response(&responses, "1"),
        CommandResponse::Opened { .. }
    ));
    assert!(matches!(
        response(&responses, "2"),
        CommandResponse::Opened { .. }
    ));
    assert_eq!(result_output(response(&responses, "3")), "first");
    assert_eq!(result_output(response(&responses, "4")), "unset");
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
        response_error(response(&responses, "2"))
            .unwrap()
            .contains("maximum")
    );
    assert_eq!(
        response_code(response(&responses, "2")),
        Some(ErrorCode::CapacityExceeded)
    );
    assert!(
        response_error(response(&responses, "3"))
            .unwrap()
            .contains("maximum")
    );
    assert_eq!(
        response_code(response(&responses, "3")),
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

    assert_eq!(result_exit_code(response(&responses, "2")), Some(0));
    assert!(alpha.join("drained").is_file());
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
        response_error(&responses[1])
            .unwrap()
            .contains("invalid request")
    );
    assert_eq!(
        response_code(&responses[1]),
        Some(ErrorCode::InvalidRequest)
    );
    assert!(
        response_error(&responses[2])
            .unwrap()
            .contains("line exceeds")
    );
    assert_eq!(
        response_code(&responses[2]),
        Some(ErrorCode::InvalidRequest)
    );
    assert!(matches!(
        response(&responses, "ok"),
        CommandResponse::Opened { .. }
    ));
}

/// Sends one request and returns its reply, so a test can choose its next
/// request from what the last one answered.
async fn exchange(
    requests: &mut DuplexStream,
    responses: &mut Lines<BufReader<DuplexStream>>,
    request: &str,
) -> CommandResponse {
    requests.write_all(request.as_bytes()).await.unwrap();
    requests.write_all(b"\n").await.unwrap();
    let response = responses.next_line().await.unwrap().unwrap();
    serde_json::from_str(&response).unwrap()
}

/// Polls until the program's output has arrived instead of sending a fixed
/// number of polls: the program starts on its own schedule, and a poll waits
/// only a few milliseconds for output.
#[tokio::test]
async fn direct_pty_session_injects_env_streams_io_and_refuses_exec() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_actor(root, "p-42");
    let (mut requests, request_reader) = tokio::io::duplex(64 * 1024);
    let (response_writer, response_reader) = tokio::io::duplex(64 * 1024);
    let protocol = run_with_limits(
        request_reader,
        response_writer,
        root.to_path_buf(),
        root.join("actors"),
        test_shell_command,
        ProtocolLimits::default(),
        |_| Ok(()),
    );
    let client = async {
        let mut responses = BufReader::new(response_reader).lines();
        exchange(
            &mut requests,
            &mut responses,
            r#"{"type":"hello","version":1}"#,
        )
        .await;
        let opened = exchange(
            &mut requests,
            &mut responses,
            r#"{"type":"open","id":"open","session":"direct","actor":"p-42","workspace":"alpha","command":["/bin/sh","-c","printf 'ENV=%s\n' \"$CUSTOM_TOKEN\"; IFS= read -r line; printf 'ECHO=%s\n' \"$line\"; sleep 5"],"env":{"CUSTOM_TOKEN":"secret-9p"}}"#,
        )
        .await;
        assert!(matches!(opened, CommandResponse::Opened { .. }));

        let mut output = Vec::new();
        for attempt in 0..250 {
            let request = match attempt {
                0 => {
                    r#"{"type":"terminal","id":"attach","session":"direct","action":"attach","data":[],"rows":24,"columns":80,"generation":1}"#
                }
                1 => {
                    r#"{"type":"terminal","id":"send","session":"direct","action":"poll","data":[104,105,10],"rows":24,"columns":80,"generation":1}"#
                }
                _ => {
                    r#"{"type":"terminal","id":"poll","session":"direct","action":"poll","data":[],"rows":24,"columns":80,"generation":1}"#
                }
            };
            let reply = exchange(&mut requests, &mut responses, request).await;
            assert_eq!(result_exit_code(&reply), Some(0), "{reply:?}");
            output.extend(
                ansi_shell_protocol::decode_bytes(result_output(&reply))
                    .expect("base64 terminal output"),
            );
            let text = String::from_utf8_lossy(&output);
            if text.contains("ENV=secret-9p") && text.contains("ECHO=hi") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("ENV=secret-9p"), "got: {text:?}");
        assert!(text.contains("ECHO=hi"), "got: {text:?}");

        let detached = exchange(
            &mut requests,
            &mut responses,
            r#"{"type":"terminal","id":"detach","session":"direct","action":"detach","data":[],"rows":24,"columns":80,"generation":1}"#,
        )
        .await;
        assert_eq!(result_exit_code(&detached), Some(0), "{detached:?}");

        let exec_refused = exchange(
            &mut requests,
            &mut responses,
            r#"{"type":"exec","id":"exec-refused","session":"direct","command":"printf nope","generation":1}"#,
        )
        .await;
        assert!(matches!(
            exec_refused,
            CommandResponse::Error {
                code: Some(ErrorCode::InvalidRequest),
                ..
            }
        ));
        assert!(
            response_error(&exec_refused)
                .unwrap_or("")
                .contains("direct PTY"),
            "unexpected error: {exec_refused:?}"
        );

        let closed = exchange(
            &mut requests,
            &mut responses,
            r#"{"type":"close","id":"close","session":"direct"}"#,
        )
        .await;
        assert!(matches!(closed, CommandResponse::Closed { .. }));
        exchange(&mut requests, &mut responses, r#"{"type":"shutdown"}"#).await;
    };

    let (protocol_result, ()) = tokio::join!(protocol, client);

    protocol_result.unwrap();
}

#[tokio::test]
async fn open_passes_env_to_bash_and_rejects_invalid_launch_options() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");

    let requests = b"{\"type\":\"open\",\"id\":\"bad-env\",\"session\":\"bad1\",\"actor\":\"p-42\",\"workspace\":\"alpha\",\"env\":{\"1INVALID\":\"x\"}}\n\
{\"type\":\"open\",\"id\":\"bad-cmd\",\"session\":\"bad2\",\"actor\":\"p-42\",\"workspace\":\"alpha\",\"command\":[\"\"]}\n\
{\"type\":\"open\",\"id\":\"bad-read-only\",\"session\":\"bad3\",\"actor\":\"p-42\",\"workspace\":\"alpha\",\"read_only\":[\"../alpha\"]}\n\
{\"type\":\"open\",\"id\":\"good\",\"session\":\"bash\",\"actor\":\"p-42\",\"workspace\":\"alpha\",\"env\":{\"ANTHROPIC_BASE_URL\":\"http://127.0.0.1:4242\"}}\n\
{\"type\":\"exec\",\"id\":\"check\",\"session\":\"bash\",\"command\":\"printf '%s' \\\"$ANTHROPIC_BASE_URL\\\"\"}\n\
{\"type\":\"close\",\"id\":\"close\",\"session\":\"bash\"}\n\
{\"type\":\"shutdown\"}\n";

    let responses = run_protocol_with_defaults(root, requests).await;
    assert_eq!(
        response_code(response(&responses, "bad-env")),
        Some(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        response_code(response(&responses, "bad-cmd")),
        Some(ErrorCode::InvalidRequest)
    );
    assert_eq!(
        response_code(response(&responses, "bad-read-only")),
        Some(ErrorCode::InvalidRequest)
    );
    assert!(matches!(
        response(&responses, "good"),
        CommandResponse::Opened { .. }
    ));
    assert_eq!(result_exit_code(response(&responses, "check")), Some(0));
    assert_eq!(
        result_output(response(&responses, "check")),
        "http://127.0.0.1:4242"
    );
    assert!(matches!(
        response(&responses, "close"),
        CommandResponse::Closed { .. }
    ));
}

#[tokio::test]
async fn hello_negotiates_llm_proxy_flag_into_hook_and_launch_options() {
    use std::sync::{Arc, Mutex};

    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    create_workspace(root, "alpha");
    create_actor(root, "p-42");

    for expected_flag in [false, true] {
        let observed_hook = Arc::new(Mutex::new(None));
        let observed_launch = Arc::new(Mutex::new(None));
        let hook_sink = Arc::clone(&observed_hook);
        let launch_sink = Arc::clone(&observed_launch);

        let hello = if expected_flag {
            "{\"type\":\"hello\",\"version\":1,\"llm_proxy\":true}\n"
        } else {
            "{\"type\":\"hello\",\"version\":1}\n"
        };
        let transcript = format!(
            "{hello}{{\"type\":\"open\",\"id\":\"1\",\"session\":\"s\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}}\n{{\"type\":\"shutdown\"}}\n"
        );
        let (mut req_w, req_r) = tokio::io::duplex(4096);
        let (resp_w, mut resp_r) = tokio::io::duplex(4096);
        let protocol = run_with_limits(
            req_r,
            resp_w,
            root.to_path_buf(),
            root.join("actors"),
            move |ws, actor, opts| {
                *launch_sink.lock().unwrap() = Some(opts.llm_proxy);
                test_shell_command(ws, actor, opts)
            },
            ProtocolLimits::default(),
            move |flag| {
                *hook_sink.lock().unwrap() = Some(flag);
                Ok(())
            },
        );
        let client = async move {
            req_w.write_all(transcript.as_bytes()).await.unwrap();
            req_w.shutdown().await.unwrap();
            let mut out = Vec::new();
            resp_r.read_to_end(&mut out).await.unwrap();
        };
        let (res, ()) = tokio::join!(protocol, client);
        res.unwrap();
        assert_eq!(*observed_hook.lock().unwrap(), Some(expected_flag));
        assert_eq!(*observed_launch.lock().unwrap(), Some(expected_flag));
    }
}
