mod support;

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ansi::host::services::{ActionBroker, Context, Operation, mcp::McpTool};
use ansi_ninep::{ActionErrorCode, ActionId, ActionOutcome};
use serde_json::json;
use support::mcp::{Reply, handshake, mcp_server};

#[test]
fn mcp_service_mount_retains_results_and_recovers_without_remote_reexecution() {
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
