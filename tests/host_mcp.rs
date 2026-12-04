mod support;

use std::net::TcpListener;
use std::sync::Arc;
use std::thread;

use ansi::host::McpPluginClient;
use ansi_plugin::ErrorCode;
use serde_json::{Value, json};
use support::mcp::{FakeMcpServer, Received, Reply, initialize_result};

/// Serves MCP at `/mcp` as the Streamable HTTP transport does: the
/// handler answers each POST, a GET for a server stream is refused, and a
/// DELETE ends the session.
fn mcp_server(handler: impl Fn(&Received) -> Reply + Send + Sync + 'static) -> FakeMcpServer {
    FakeMcpServer::start(move |request| {
        assert_eq!(request.path, "/mcp", "unexpected request {request:?}");
        match request.method.as_str() {
            "POST" => handler(request),
            "GET" => Reply::empty(405),
            "DELETE" => Reply::empty(200),
            method => panic!("unexpected method {method}"),
        }
    })
}

fn handshake(request: &Received) -> Option<Reply> {
    match request.rpc_method() {
        "initialize" => Some(Reply::result(request, initialize_result())),
        "notifications/initialized" => Some(Reply::accepted()),
        "tools/list" | "tools/call" => None,
        method => panic!("unexpected method {method}"),
    }
}

fn methods(received: &[Received]) -> Vec<&str> {
    let mut methods = Vec::new();
    for request in received {
        methods.push(request.rpc_method());
    }
    methods
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_completes_the_handshake_and_echoes_the_session() {
    let server = mcp_server(|request| match request.rpc_method() {
        "initialize" => {
            let mut reply = Reply::result(request, initialize_result());
            reply.session_id = Some("session-7".to_owned());
            reply
        }
        "notifications/initialized" => Reply::accepted(),
        "tools/list" => Reply::result(request, json!({"tools": []})),
        method => panic!("unexpected method {method}"),
    });

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect("connect");
    client.list_tools().await.expect("list tools");

    let received = server.posted();
    assert_eq!(
        methods(&received),
        ["initialize", "notifications/initialized", "tools/list"]
    );
    let initialize = &received[0];
    assert!(initialize.message["id"].is_number());
    assert_eq!(
        initialize.message["params"]["protocolVersion"],
        "2025-06-18"
    );
    assert_eq!(initialize.message["params"]["clientInfo"]["name"], "ansi");
    let accept = initialize
        .headers
        .get("accept")
        .expect("the request says what it accepts");
    let mut accepted = Vec::new();
    for mime_type in accept.split(',') {
        accepted.push(mime_type.trim());
    }
    accepted.sort_unstable();
    assert_eq!(accepted, ["application/json", "text/event-stream"]);
    assert_eq!(
        initialize.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(initialize.headers.get("mcp-session-id"), None);
    let initialized = &received[1];
    assert_eq!(initialized.message.get("id"), None);
    assert_eq!(
        initialized
            .headers
            .get("mcp-session-id")
            .map(String::as_str),
        Some("session-7")
    );
    assert_eq!(
        initialized
            .headers
            .get("mcp-protocol-version")
            .map(String::as_str),
        Some("2025-06-18")
    );
    let list = &received[2];
    assert_eq!(
        list.headers.get("mcp-session-id").map(String::as_str),
        Some("session-7")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_request_carries_the_bearer_token_and_extra_headers() {
    let server = mcp_server(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(request, json!({"tools": []})),
    });
    let project = ("x-goog-user-project".to_owned(), "proj-1".to_owned());

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[project])
        .await
        .expect("connect");
    client.list_tools().await.expect("list tools");

    let received = server.posted();
    assert_eq!(received.len(), 3);
    for request in &received {
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer secret-token")
        );
        assert_eq!(
            request
                .headers
                .get("x-goog-user-project")
                .map(String::as_str),
            Some("proj-1")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_tools_follows_the_cursor_across_pages() {
    let server = mcp_server(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        match request.message["params"]
            .get("cursor")
            .and_then(Value::as_str)
        {
            None => Reply::result(
                request,
                json!({
                    "tools": [{
                        "name": "get_thread",
                        "description": "Reads one thread.",
                        "inputSchema": {"type": "object", "required": ["threadId"]},
                    }],
                    "nextCursor": "page-2",
                }),
            ),
            Some("page-2") => Reply::result(
                request,
                json!({"tools": [{"name": "search", "inputSchema": {"type": "object"}}]}),
            ),
            Some(cursor) => panic!("unexpected cursor {cursor}"),
        }
    });

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect("connect");
    let catalogue = client.list_tools().await.expect("list tools");

    assert_eq!(catalogue.names(), ["get_thread", "search"]);
    let get_thread = catalogue.get("get_thread").expect("get_thread is listed");
    assert_eq!(get_thread.description, "Reads one thread.");
    assert_eq!(
        get_thread.input_schema,
        json!({"type": "object", "required": ["threadId"]})
    );
    let search = catalogue.get("search").expect("search is listed");
    assert_eq!(search.description, "");
    assert_eq!(methods(&server.posted()).len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_tool_returns_structured_content() {
    let server = mcp_server(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({
                "content": [{"type": "text", "text": "ignored"}],
                "structuredContent": {"subject": "Invoice"},
            }),
        ),
    });

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect("connect");
    let result = client
        .call_tool("get_thread", &json!({"threadId": "18c4"}))
        .await
        .expect("call the tool");

    assert_eq!(result, json!({"subject": "Invoice"}));
    let received = server.posted();
    let call = &received[2];
    assert_eq!(call.message["method"], "tools/call");
    assert_eq!(call.message["params"]["name"], "get_thread");
    assert_eq!(
        call.message["params"]["arguments"],
        json!({"threadId": "18c4"})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_tool_parses_a_single_json_text_item() {
    let server = mcp_server(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({"content": [{"type": "text", "text": "{\"count\": 3}"}]}),
        ),
    });

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect("connect");
    let result = client
        .call_tool("count", &json!({}))
        .await
        .expect("call the tool");

    assert_eq!(result, json!({"count": 3}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_tool_joins_plain_text_items() {
    let server = mcp_server(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({"content": [
                {"type": "text", "text": "first"},
                {"type": "image", "data": "", "mimeType": "image/png"},
                {"type": "text", "text": "second"},
            ]}),
        ),
    });

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect("connect");
    let result = client
        .call_tool("describe", &json!({}))
        .await
        .expect("call the tool");

    assert_eq!(result, json!("first\nsecond"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_tool_reports_an_error_result() {
    let server = mcp_server(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({"isError": true, "content": [{"type": "text", "text": "quota exceeded"}]}),
        ),
    });

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect("connect");
    let error = client
        .call_tool("search", &json!({}))
        .await
        .expect_err("the tool reported an error");

    assert_eq!(error.code, ErrorCode::ConnectorUnavailable);
    assert_eq!(error.message, "quota exceeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_result_opening_with_the_invalid_params_code_is_invalid_arguments() {
    let server = mcp_server(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({"isError": true, "content": [{"type": "text", "text": "MCP error -32602: Invalid enum value"}]}),
        ),
    });

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect("connect");
    let error = client
        .call_tool("search", &json!({}))
        .await
        .expect_err("the tool refused the arguments");

    assert_eq!(error.code, ErrorCode::InvalidArguments);
    assert_eq!(error.message, "MCP error -32602: Invalid enum value");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_may_arrive_as_an_event_stream() {
    let server = mcp_server(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        let id = request.message["id"].clone();
        let notification =
            json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {}});
        let response =
            json!({"jsonrpc": "2.0", "id": id, "result": {"structuredContent": {"ok": true}}});
        Reply {
            status: 200,
            content_type: "text/event-stream",
            body: format!(
                ": keep-alive\r\n\r\nevent: message\r\ndata: {notification}\r\n\r\nid: 42\r\ndata: {response}\r\n\r\n"
            ),
            session_id: None,
        }
    });

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect("connect");
    let result = client
        .call_tool("ping", &json!({}))
        .await
        .expect("call the tool");

    assert_eq!(result, json!({"ok": true}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unauthorized_status_requires_authentication() {
    let server = mcp_server(|_| Reply::json(401, json!({"error": "invalid_token"})));

    let error = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect_err("rejected");

    assert_eq!(
        error.code,
        ErrorCode::AuthenticationRequired,
        "{}",
        error.message
    );
    assert!(
        !error.message.contains("secret-token"),
        "the message leaks the token: {}",
        error.message
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_statuses_map_onto_plugin_codes() {
    let cases = [
        (403, ErrorCode::AuthorizationScopeRequired),
        (404, ErrorCode::NotFound),
        (429, ErrorCode::RateLimited),
        (503, ErrorCode::ConnectorUnavailable),
    ];
    for (status, code) in cases {
        let server = mcp_server(move |_| Reply::json(status, json!({})));
        let error = McpPluginClient::connect(&server.url(), "secret-token", &[])
            .await
            .expect_err("rejected");
        assert_eq!(error.code, code, "HTTP {status}: {}", error.message);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_json_rpc_error_maps_onto_a_plugin_code() {
    let server = mcp_server(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        let id = request.message["id"].clone();
        let code = match request.message["params"]["name"].as_str() {
            Some("invalid") => -32602,
            Some(_) | None => -32603,
        };
        Reply::json(
            200,
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": "rejected"}}),
        )
    });

    let client = McpPluginClient::connect(&server.url(), "secret-token", &[])
        .await
        .expect("connect");
    let invalid = client
        .call_tool("invalid", &json!({}))
        .await
        .expect_err("invalid params");
    let internal = client
        .call_tool("internal", &json!({}))
        .await
        .expect_err("internal error");

    assert_eq!(invalid.code, ErrorCode::InvalidArguments);
    assert_eq!(invalid.message, "rejected");
    assert_eq!(internal.code, ErrorCode::ConnectorUnavailable);
    assert_eq!(internal.message, "rejected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_server_is_unavailable() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
    let address = listener.local_addr().expect("read the bound address");
    drop(listener);

    let error = McpPluginClient::connect(&format!("http://{address}/mcp"), "secret-token", &[])
        .await
        .expect_err("nothing listens");

    assert_eq!(error.code, ErrorCode::ConnectorUnavailable);
    assert!(!error.message.contains("secret-token"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_mcp_client_preserves_catalogue_metadata_and_complete_error_results() {
    let server = mcp_server(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        if request.rpc_method() == "tools/list" {
            return Reply::result(
                request,
                json!({"tools":[{
                    "name":"inspect", "title":"Inspect a resource", "description":"Inspect.",
                    "inputSchema":{"type":"object"}, "outputSchema":{"type":"object"},
                    "annotations":{"readOnlyHint":true}, "_meta":{"source":"fixture"}
                }]}),
            );
        }
        Reply::result(
            request,
            json!({
                "content":[
                    {"type":"text","text":"Could not complete"},
                    {"type":"image","mimeType":"image/png","data":"aW1hZ2U="},
                    {"type":"resource_link","uri":"file:///report","name":"report"}
                ],
                "structuredContent":{"partial":true},
                "isError":true,
                "_meta":{"request":"42"}
            }),
        )
    });
    let client = ansi::host::mcp::client::McpClient::connect(&server.url(), "secret-token", &[])
        .await
        .unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    let tool = serde_json::to_value(&tools[0]).unwrap();
    assert_eq!(tool["title"], "Inspect a resource");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["outputSchema"], json!({"type":"object"}));
    assert_eq!(tool["_meta"]["source"], "fixture");
    let result = client.call_tool("inspect", &json!({})).await.unwrap();
    assert_eq!(result.is_error, Some(true));
    let result = serde_json::to_value(result).unwrap();
    assert_eq!(result["content"].as_array().unwrap().len(), 3);
    assert_eq!(result["content"][1]["data"], "aW1hZ2U=");
    assert_eq!(result["content"][2]["uri"], "file:///report");
    assert_eq!(result["structuredContent"]["partial"], true);
    assert_eq!(result["_meta"]["request"], "42");
    let before = server.posted().len();
    let error = client
        .call_tool("inspect", &json!([1, 2]))
        .await
        .unwrap_err();
    assert_eq!(
        error.code,
        ansi::host::mcp::client::ErrorKind::InvalidArguments
    );
    assert_eq!(server.posted().len(), before);
    client.close().await;
}

#[test]
fn mcp_service_mount_retains_results_and_recovers_without_remote_reexecution() {
    use ansi::host::services::{ActionBroker, Context, Operation, mcp::McpTool};
    use ansi_ninep::{ActionErrorCode, ActionId, ActionOutcome};
    use std::time::{Duration, Instant};

    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("journal.sqlite");
    let server = mcp_server(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        if request.rpc_method() == "tools/list" {
            return Reply::result(
                request,
                json!({"tools":[{
                    "name":"inspect", "description":"Inspect a resource.",
                    "inputSchema":{"type":"object"}
                }]}),
            );
        }
        assert_eq!(request.rpc_method(), "tools/call");
        Reply::result(
            request,
            json!({
                "content":[{"type":"image","mimeType":"image/png","data":"aW1hZ2U="}],
                "structuredContent":{"partial":true}, "isError":true, "_meta":{"request":"42"}
            }),
        )
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().unwrap());
    let client = Arc::new(
        runtime
            .block_on(ansi::host::mcp::client::McpClient::connect(
                &server.url(),
                "token",
                &[],
            ))
            .unwrap(),
    );
    let mut tools = McpTool::discover(client, runtime).unwrap();
    let operation = Arc::new(tools.remove(0));
    assert_eq!(operation.descriptor().name, "inspect");
    assert_eq!(operation.schema(), json!({"type":"object"}));
    let cancelled = operation
        .execute(
            json!({}),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        )
        .unwrap();
    match cancelled {
        ansi::host::services::Outcome::Cancelled(value) => {
            assert_eq!(value["error"]["code"], "cancelled")
        }
        ansi::host::services::Outcome::Succeeded(value)
        | ansi::host::services::Outcome::Failed(value) => panic!("unexpected outcome: {value}"),
    }
    for request in server.posted() {
        assert_ne!(
            request.rpc_method(),
            "tools/call",
            "cancelled work must not be submitted"
        );
    }
    let op: Arc<dyn Operation> = operation;
    let id: ActionId = "fixture.inspect".parse().unwrap();
    let ctx = Context::new("session".into(), "run".into(), database.clone());
    let broker = Arc::new(ActionBroker::new());
    let bad = broker
        .submit(
            &id,
            Some("read"),
            None,
            &ctx,
            &op,
            Some("invalid"),
            json!([]),
        )
        .unwrap();
    assert!(
        matches!(bad, ActionOutcome::Refused(err) if err.code == ActionErrorCode::ValidationFailed)
    );

    let call = match broker
        .submit(&id, Some("read"), None, &ctx, &op, Some("key"), json!({}))
        .unwrap()
    {
        ActionOutcome::Admitted { invocation, .. } => invocation,
        ActionOutcome::Refused(err) => panic!("unexpected refusal: {err:?}"),
        ActionOutcome::Sync(_) => panic!("broker submissions are asynchronous"),
    };
    let dispatch = ansi_dispatch::Dispatch::open(&database).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    let event = loop {
        if let Some(event) = dispatch
            .get_event(&format!("ansi.action.finished:{}", call.id()))
            .unwrap()
        {
            break event;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(event.payload["state"], "failed");
    let result = dispatch
        .trace_object(event.payload["result_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(result.data["result"]["content"][0]["data"], "aW1hZ2U=");
    assert_eq!(result.data["result"]["structuredContent"]["partial"], true);
    assert_eq!(result.data["result"]["_meta"]["request"], "42");
    let conflict = broker
        .submit(
            &id,
            Some("read"),
            None,
            &ctx,
            &op,
            Some("key"),
            json!({"different":true}),
        )
        .unwrap();
    assert!(
        matches!(conflict, ActionOutcome::Refused(err) if err.code == ActionErrorCode::KeyConflict)
    );
    let restarted = Arc::new(ActionBroker::new());
    let recovered = match restarted
        .submit(&id, Some("read"), None, &ctx, &op, Some("key"), json!({}))
        .unwrap()
    {
        ActionOutcome::Admitted { invocation, .. } => invocation,
        ActionOutcome::Refused(err) => panic!("unexpected refusal: {err:?}"),
        ActionOutcome::Sync(_) => panic!("broker submissions are asynchronous"),
    };
    assert_eq!(recovered.id(), call.id());
    let mut calls = 0;
    for request in server.posted() {
        if request.rpc_method() == "tools/call" {
            calls += 1;
        }
    }
    assert_eq!(calls, 1);
}

const STDIO_MCP_SCRIPT: &str = r#"
import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        result = {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "stdio-test", "version": "1"},
        }
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        result = {
            "tools": [{
                "name": "inspect_env",
                "description": "Echo forwarded env and cwd",
                "inputSchema": {"type": "object", "properties": {"note": {"type": "string"}}},
            }]
        }
    elif method == "tools/call":
        args = msg.get("params", {}).get("arguments") or {}
        result = {
            "content": [],
            "structuredContent": {
                "note": args.get("note"),
                "allowed": os.environ.get("ALLOWED_SECRET"),
                "leaked": os.environ.get("UNLISTED_SECRET"),
                "cwd": os.getcwd(),
            },
        }
    else:
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg_id, "result": result}) + "\n")
    sys.stdout.flush()
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthenticated_http_client_sends_custom_headers_without_authorization() {
    let server = mcp_server(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        let id = request.message["id"].clone();
        assert_eq!(request.bearer(), None, "must not attach Authorization");
        assert_eq!(request.header("x-api-key"), Some("Key secret-123"));
        Reply::json(
            200,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"content": [], "structuredContent": {"ok": true}},
            }),
        )
    });

    let client = McpPluginClient::connect_unauthenticated(
        &server.url(),
        &[("x-api-key".to_owned(), "Key secret-123".to_owned())],
    )
    .await
    .expect("connect unauthenticated with custom header");
    let result = client.call_tool("ping", &json!({})).await.unwrap();
    assert_eq!(result, json!({"ok": true}));
    client.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_mcp_client_discovers_calls_and_isolates_environment() {
    let dir = tempfile::tempdir().unwrap();
    let command = vec![
        "python3".to_owned(),
        "-u".to_owned(),
        "-c".to_owned(),
        STDIO_MCP_SCRIPT.to_owned(),
    ];
    let env = vec![("ALLOWED_SECRET".to_owned(), "top-secret".to_owned())];
    let client = McpPluginClient::connect_stdio(&command, &env, Some(dir.path()))
        .await
        .expect("spawn stdio MCP");
    let catalogue = client.list_tools().await.expect("list stdio tools");
    assert!(catalogue.get("inspect_env").is_some());
    let result = client
        .call_tool("inspect_env", &json!({"note": "hello"}))
        .await
        .expect("call stdio tool");
    assert_eq!(result["note"], "hello");
    assert_eq!(result["allowed"], "top-secret");
    assert!(result["leaked"].is_null());
    let expected_cwd = std::fs::canonicalize(dir.path()).unwrap();
    let actual_cwd = std::fs::canonicalize(result["cwd"].as_str().unwrap()).unwrap();
    assert_eq!(actual_cwd, expected_cwd);
    client.close().await;

    // A crashing stdio process reports its captured stderr in the error message.
    let failing = vec![
        "python3".to_owned(),
        "-c".to_owned(),
        "import sys; sys.stderr.write('boom from stdio\\n'); sys.exit(1)".to_owned(),
    ];
    let error = McpPluginClient::connect_stdio(&failing, &[], None)
        .await
        .expect_err("crashing process must fail");
    assert_eq!(error.code, ErrorCode::ConnectorUnavailable);
    assert!(error.message.contains("boom from stdio"), "{error}");
}
