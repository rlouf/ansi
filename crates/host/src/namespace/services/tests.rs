#![cfg(test)]
use super::WebSearchConfig;
use super::web::WebSearch;
use super::*;
use crate::broker::{ACTION_ADMITTED, ACTION_FINISHED, make_object, persist_object, record_event};
use ansi_dispatch::Dispatch;
use ansi_journal::Event;
use ansi_ninep::{ActionErrorCode, ActionId, ActionOutcome, Invocation};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[test]
fn now_is_read_only_and_refreshes_on_open() {
    let namespace = namespace::Namespace::new().unwrap();
    let binding = namespace.binding("clock-test").unwrap();
    let mut client = ansi_ninep::Client::connect(namespace.server.socket(), &binding).unwrap();
    let before = jiff::Timestamp::now();
    let fid = client.open_for_reading("now").unwrap();
    let first = client.read_fid_at(&fid, 0).unwrap();
    let after = jiff::Timestamp::now();
    let timestamp = String::from_utf8(first.clone()).unwrap();
    assert!(timestamp.ends_with("Z\n"));
    let timestamp: jiff::Timestamp = timestamp.trim().parse().unwrap();
    assert!(timestamp >= before && timestamp <= after);
    std::thread::sleep(Duration::from_millis(2));
    assert_eq!(client.read_fid_at(&fid, 0).unwrap(), first);
    assert_eq!(client.read_fid_at(&fid, 10).unwrap(), first[10..]);
    client.close(fid).unwrap();
    let next = String::from_utf8(client.read("now").unwrap()).unwrap();
    let next: jiff::Timestamp = next.trim().parse().unwrap();
    assert!(next > timestamp);
    assert!(client.call("now", b"change the clock\n").is_err());
}

fn context(database: PathBuf, port: u16) -> (Context, Arc<dyn Operation>) {
    (
        Context::new("session-1".into(), "run-1".into(), database),
        Arc::new(WebSearch::new(
            WebSearchConfig::from_responses_endpoint(
                &format!("http://127.0.0.1:{port}/responses"),
                "test",
                "session-1",
            )
            .unwrap(),
        )),
    )
}

fn admit(
    broker: &Arc<ActionBroker>,
    id: &str,
    ctx: &Context,
    op: &Arc<dyn Operation>,
    key: &str,
    input: Value,
) -> Result<Arc<Invocation>, ActionErrorCode> {
    let id: ActionId = id.parse().unwrap();
    match broker
        .submit(&id, Some("read"), None, ctx, op, Some(key), input)
        .unwrap()
    {
        ActionOutcome::Admitted { invocation, .. } => Ok(invocation),
        ActionOutcome::Refused(err) => Err(err.code),
        ActionOutcome::Sync(_) => panic!("broker submissions are always asynchronous"),
    }
}

#[test]
fn search_is_journaled_retained_and_recovered_without_reexecution() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("ansi.sqlite");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let db = database.clone();
    let worker = std::thread::spawn(move || {
        let (mut stream, _address) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut request = [0; 8192];
        let count = stream.read(&mut request).unwrap();
        assert!(String::from_utf8_lossy(&request[..count]).contains("/alpha/search"));
        let events = Dispatch::open(&db)
            .unwrap()
            .list_events(&ansi_journal::EventFilter {
                event_type: Some(ACTION_ADMITTED.into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 1, "admission must be durable before HTTP");
        let body = r#"{"output":"Found one","results":[{"url":"https://example.test","title":"A result"}]}"#;
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    });
    let (ctx, op) = context(database.clone(), port);
    let broker = Arc::new(ActionBroker::new());
    let input = json!({"query":"9P"});
    let call = admit(&broker, "web.search", &ctx, &op, "first", input.clone()).unwrap();
    completed(&ctx, &call);
    worker.join().unwrap();
    assert!(Arc::ptr_eq(
        &call,
        &admit(&broker, "web.search", &ctx, &op, "first", input.clone()).unwrap()
    ));
    assert_eq!(
        admit(
            &broker,
            "web.search",
            &ctx,
            &op,
            "first",
            json!({"query":"different"})
        )
        .err()
        .unwrap(),
        ActionErrorCode::KeyConflict
    );
    drop(broker);
    let restarted = Arc::new(ActionBroker::new());
    let recovered = admit(&restarted, "web.search", &ctx, &op, "first", input).unwrap();
    assert_eq!(call.id(), recovered.id());
    let dispatch = Dispatch::open(&database).unwrap();
    let event = dispatch
        .get_event(&format!("{ACTION_FINISHED}:{}", call.id()))
        .unwrap()
        .unwrap();
    let id = event.payload["result_id"].as_str().unwrap();
    let result = dispatch.trace_object(id).unwrap().unwrap();
    assert_eq!(result.data["result"]["ok"], true);
}

#[test]
fn invalid_input_admits_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let (ctx, op) = context(directory.path().join("db"), 1);
    let broker = Arc::new(ActionBroker::new());
    for input in [
        json!({"query":""}),
        json!({"query":"   "}),
        json!({"query":"q","actor":"someone"}),
        json!({"query":"q","limit":0}),
    ] {
        assert_eq!(
            admit(&broker, "web.search", &ctx, &op, "id", input)
                .err()
                .unwrap(),
            ActionErrorCode::ValidationFailed
        );
    }
    assert!(!ctx.database.exists());
}

struct Echo(std::sync::atomic::AtomicUsize);
impl Operation for Echo {
    fn help(&self) -> String {
        "Echo input\n".into()
    }
    fn schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn validate(&self, input: &Value) -> io::Result<()> {
        if input.is_object() {
            Ok(())
        } else {
            Err(io::ErrorKind::InvalidInput.into())
        }
    }
    fn execute(&self, input: Value, _cancellation: Arc<AtomicBool>) -> io::Result<Outcome> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Outcome::Succeeded(input))
    }
}

fn completed(context: &Context, invocation: &Invocation) -> Event {
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(event) = Dispatch::open(&context.database)
            .unwrap()
            .get_event(&format!("{ACTION_FINISHED}:{}", invocation.id()))
            .unwrap()
        {
            return event;
        }
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn another_operation_reuses_lifecycle_and_keys_are_scoped_to_tool_and_session() {
    let directory = tempfile::tempdir().unwrap();
    let (ctx, _operation) = context(directory.path().join("db"), 1);
    let echo: Arc<dyn Operation> = Arc::new(Echo(std::sync::atomic::AtomicUsize::new(0)));
    let broker = Arc::new(ActionBroker::new());
    let mut workers = Vec::new();
    for _attempt in 0..8 {
        let broker = Arc::clone(&broker);
        let ctx = ctx.clone();
        let echo = Arc::clone(&echo);
        workers.push(std::thread::spawn(move || {
            admit(
                &broker,
                "test.echo",
                &ctx,
                &echo,
                "same-key",
                json!({"message":"hello"}),
            )
            .unwrap()
        }));
    }
    let invocation = workers.pop().unwrap().join().unwrap();
    for worker in workers {
        assert!(Arc::ptr_eq(&invocation, &worker.join().unwrap()));
    }
    let event = completed(&ctx, &invocation);
    assert_eq!(event.payload["state"], "succeeded");
    let dispatch = Dispatch::open(&ctx.database).unwrap();
    let result = dispatch
        .trace_object(event.payload["result_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(result.data["result"], json!({"message":"hello"}));
    let other = admit(
        &broker,
        "test.other",
        &ctx,
        &echo,
        "same-key",
        json!({"message":"hello"}),
    )
    .unwrap();
    assert_ne!(invocation.id(), other.id());
    completed(&ctx, &other);
    let mut peer = ctx.clone();
    peer.session = "peer".into();
    let other = admit(
        &broker,
        "test.echo",
        &peer,
        &echo,
        "same-key",
        json!({"message":"hello"}),
    )
    .unwrap();
    assert_ne!(invocation.id(), other.id());
    completed(&peer, &other);
}

#[test]
fn unfinished_admission_recovers_as_unknown_without_executing() {
    let directory = tempfile::tempdir().unwrap();
    let (ctx, _operation) = context(directory.path().join("db"), 1);
    let input = json!({"message":"hello"});
    let key = "interrupted";
    let name = "test.echo";
    let id = blake3::hash(&serde_json::to_vec(&json!([ctx.session, name, key])).unwrap())
        .to_hex()
        .to_string();
    let (input_id, object) = make_object("input", input.clone()).unwrap();
    persist_object(&ctx, &input_id, object).unwrap();
    record_event(
        &ctx,
        ACTION_ADMITTED,
        &id,
        json!({"action":name,"invocation":id,"key":key,"input_id":input_id}),
        None,
    )
    .unwrap();
    let echo_counter = Arc::new(Echo(std::sync::atomic::AtomicUsize::new(0)));
    let echo: Arc<dyn Operation> = Arc::clone(&echo_counter) as Arc<dyn Operation>;
    let broker = Arc::new(ActionBroker::new());
    let invocation = admit(&broker, name, &ctx, &echo, key, input).unwrap();
    let event = completed(&ctx, &invocation);
    assert_eq!(event.payload["state"], "unknown");
    assert_eq!(echo_counter.0.load(Ordering::SeqCst), 0);
}

#[test]
fn events_namespace_validates_stages_and_enforces_delegated_child_guardrails() {
    use ansi_dispatch::{AttemptControl, QueueItemId};
    use ansi_ninep::Client;
    use serde_json::Map;

    let namespace = super::namespace::Namespace::new().unwrap();
    let actor = namespace.binding("session-events").unwrap();
    let mut client = Client::attach(namespace.server.socket(), "").unwrap();

    // Before a run begins, trigger.json reports none and publish is refused.
    let trigger: Value = serde_json::from_slice(
        &client
            .read(&format!("{actor}/events/trigger.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(trigger["status"], "none");
    // Executable stubs live at /events/{publish,wait,cancel}.
    for name in ["publish", "wait", "cancel"] {
        let mode = client.mode(&format!("{actor}/events/{name}")).unwrap();
        assert_eq!(mode & 0o777, 0o555);
    }
    let reply = client
        .invoke_action(
            &format!("{actor}/.actions/events/publish"),
            &ansi_ninep::ActionRequest {
                key: None,
                input: json!({"type": "docs.updated", "payload": {}}),
            },
        )
        .unwrap();
    assert!(matches!(reply, ansi_ninep::ActionReply::Refused { .. }));

    let mut publishable = BTreeMap::new();
    let schema = json!({
        "type": "object",
        "required": ["file"],
        "properties": {"file": {"type": "string"}},
        "additionalProperties": false
    })
    .as_object()
    .unwrap()
    .clone();
    publishable.insert("docs.updated".to_owned(), Some(schema));
    publishable.insert("docs.ping".to_owned(), None);

    let trigger_event = Event {
        id: "evt_trigger".to_owned(),
        event_type: "git.push".to_owned(),
        source: "adapter:github".to_owned(),
        payload: json!({"ref": "refs/heads/main"})
            .as_object()
            .unwrap()
            .clone(),
        idempotency_key: None,
        caused_by: None,
        session_id: Some("session-events".to_owned()),
        run_id: Some("run-1".to_owned()),
        turn_id: None,
        timestamp_ms: 42,
        cursor: Some(1),
    };
    namespace
        .begin_events(
            "session-events",
            super::events::EventRunConfig {
                queue_item_id: "qi_evt_trigger_docs".parse::<QueueItemId>().unwrap(),
                agent_slug: "docs".to_owned(),
                session_id: "session-events".to_owned(),
                trigger: trigger_event,
                publishable: publishable.clone(),
                allow_publish: true,
                children: None,
                mail: None,
            },
        )
        .unwrap();

    let trigger: Value = serde_json::from_slice(
        &client
            .read(&format!("{actor}/events/trigger.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(trigger["id"], "evt_trigger");
    assert_eq!(trigger["type"], "git.push");
    assert_eq!(trigger["payload"]["ref"], "refs/heads/main");

    let schemas = client.list(&format!("{actor}/events/schemas")).unwrap();
    assert_eq!(schemas, vec!["docs.ping.json", "docs.updated.json"]);
    let loaded_schema: Value = serde_json::from_slice(
        &client
            .read(&format!("{actor}/events/schemas/docs.updated.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(loaded_schema["required"], json!(["file"]));
    let untyped_schema: Value = serde_json::from_slice(
        &client
            .read(&format!("{actor}/events/schemas/docs.ping.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(untyped_schema, json!({}));

    // Undeclared event type and schema-invalid payload are refused.
    assert!(matches!(
        client
            .invoke_action(
                &format!("{actor}/.actions/events/publish"),
                &ansi_ninep::ActionRequest {
                    key: None,
                    input: json!({"type": "other.event", "payload": {}}),
                },
            )
            .unwrap(),
        ansi_ninep::ActionReply::Refused { .. }
    ));
    assert!(matches!(
        client
            .invoke_action(
                &format!("{actor}/.actions/events/publish"),
                &ansi_ninep::ActionRequest {
                    key: None,
                    input: json!({"type": "docs.updated", "payload": {"wrong": 1}}),
                },
            )
            .unwrap(),
        ansi_ninep::ActionReply::Refused { .. }
    ));

    // A where clause that could never match is refused before it is staged.
    for (clause, reason) in [
        (
            json!({"review.state": {"matches": "approved"}}),
            "uses an unknown operator",
        ),
        (json!(["review.state"]), "is not of type \"object\""),
    ] {
        let ansi_ninep::ActionReply::Refused { error, .. } = client
            .invoke_action(
                &format!("{actor}/.actions/events/wait"),
                &ansi_ninep::ActionRequest {
                    key: None,
                    input: json!({"type": "docs.ack", "where": clause}),
                },
            )
            .unwrap()
        else {
            panic!("expected a refusal");
        };
        assert!(error.message.contains(reason), "{}", error.message);
    }

    // A wait takes one event or a list of arms, and each arm is checked.
    for (input, reason) in [
        (
            json!({"any": [{"type": "docs.ack"}], "all": [{"type": "docs.ack"}]}),
            "--any or --all, not both",
        ),
        (
            json!({"any": [{"type": "docs.ack"}], "type": "docs.nack"}),
            "put it inside the --any arms",
        ),
        (json!({"all": []}), "between 1 and 16 arms"),
        (json!({"any": [{"where": {}}]}), "arm 0: type must be"),
        (
            json!({"all": [{"type": "docs.ack", "session": "other"}]}),
            "unknown key \"session\"",
        ),
        (
            json!({"any": [{"type": "docs.ack", "where": {"a": {"matches": "b"}}}]}),
            "arm 0: where predicate",
        ),
    ] {
        let ansi_ninep::ActionReply::Refused { error, .. } = client
            .invoke_action(
                &format!("{actor}/.actions/events/wait"),
                &ansi_ninep::ActionRequest { key: None, input },
            )
            .unwrap()
        else {
            panic!("expected a refusal: {reason}");
        };
        assert!(error.message.contains(reason), "{}", error.message);
    }

    // Valid publish, wait, and cancel stage in monotonic order.
    let ansi_ninep::ActionReply::Sync { result: reply, .. } = client
        .invoke_action(
            &format!("{actor}/.actions/events/publish"),
            &ansi_ninep::ActionRequest {
                key: None,
                input: json!({"type": "docs.updated", "payload": {"file": "README.md"}}),
            },
        )
        .unwrap()
    else {
        panic!("expected sync reply");
    };
    assert_eq!(reply["staged"], true);
    assert_eq!(reply["position"], 0);
    let ansi_ninep::ActionReply::Sync {
        result: wait_reply, ..
    } = client
        .invoke_action(
            &format!("{actor}/.actions/events/wait"),
            &ansi_ninep::ActionRequest {
                key: None,
                input: json!({
                    "type": "docs.ack",
                    "fields": {"file": "README.md"},
                    "where": {"review.state": ["approved", "changes_requested"]},
                }),
            },
        )
        .unwrap()
    else {
        panic!("expected sync reply");
    };
    assert_eq!(wait_reply["position"], 1);
    // A session holds one wait, so a second one in the turn is refused.
    let ansi_ninep::ActionReply::Refused { error, .. } = client
        .invoke_action(
            &format!("{actor}/.actions/events/wait"),
            &ansi_ninep::ActionRequest {
                key: None,
                input: json!({"type": "docs.nack"}),
            },
        )
        .unwrap()
    else {
        panic!("expected a refusal");
    };
    assert!(
        error.message.contains("already staged a wait"),
        "{}",
        error.message
    );
    let ansi_ninep::ActionReply::Sync {
        result: cancel_reply,
        ..
    } = client
        .invoke_action(
            &format!("{actor}/.actions/events/cancel"),
            &ansi_ninep::ActionRequest {
                key: None,
                input: json!({"handle": "wait_old", "reason": "superseded"}),
            },
        )
        .unwrap()
    else {
        panic!("expected sync reply");
    };
    assert_eq!(cancel_reply["position"], 2);

    let pending =
        String::from_utf8(client.read(&format!("{actor}/events/pending")).unwrap()).unwrap();
    assert_eq!(pending.lines().count(), 3);
    let pending_wait: Value = serde_json::from_str(pending.lines().nth(1).unwrap()).unwrap();
    assert_eq!(
        pending_wait["where"],
        json!({"review.state": ["approved", "changes_requested"]})
    );

    let staged = namespace.take_staged_events("session-events").unwrap();
    assert_eq!(staged.len(), 3);
    assert!(matches!(
        &staged[0],
        AttemptControl::Publish { event_type, position: 0, .. } if event_type == "docs.updated"
    ));
    assert!(matches!(
        &staged[1],
        AttemptControl::Wait { arms, mode: ansi_dispatch::WaitMode::Any, position: 1, .. }
            if arms.len() == 1
                && arms[0].event_type() == "docs.ack"
                && arms[0].filter()["review.state"] == json!(["approved", "changes_requested"])
    ));
    assert!(matches!(
        &staged[2],
        AttemptControl::Cancel { handle, position: 2, .. } if handle == "wait_old"
    ));

    // A wait on several arms stages as one control and reads back whole.
    namespace
        .begin_events(
            "session-events",
            super::events::EventRunConfig {
                queue_item_id: "qi_next_1_docs".parse::<QueueItemId>().unwrap(),
                agent_slug: "docs".to_owned(),
                session_id: "session-events".to_owned(),
                trigger: Event {
                    id: "evt_next".to_owned(),
                    event_type: "session.message.requested".to_owned(),
                    source: "ansi".to_owned(),
                    payload: Map::new(),
                    idempotency_key: None,
                    caused_by: None,
                    session_id: Some("session-events".to_owned()),
                    run_id: None,
                    turn_id: None,
                    timestamp_ms: 42,
                    cursor: Some(2),
                },
                publishable: publishable.clone(),
                allow_publish: true,
                children: None,
                mail: None,
            },
        )
        .unwrap();
    let ansi_ninep::ActionReply::Sync { result: set, .. } = client
        .invoke_action(
            &format!("{actor}/.actions/events/wait"),
            &ansi_ninep::ActionRequest {
                key: None,
                input: json!({
                    "all": [
                        {"type": "docs.ack", "where": {"review.state": "approved"}},
                        {"type": "build.finished", "fields": {"branch": "main"}},
                    ],
                    "deadline": "2026-12-10T09:00:00Z",
                }),
            },
        )
        .unwrap()
    else {
        panic!("expected sync reply");
    };
    assert_eq!((&set["mode"], &set["arms"]), (&json!("all"), &json!(2)));
    let pending =
        String::from_utf8(client.read(&format!("{actor}/events/pending")).unwrap()).unwrap();
    let pending_set: Value = serde_json::from_str(pending.lines().last().unwrap()).unwrap();
    assert_eq!(pending_set["mode"], "all");
    assert_eq!(pending_set["arms"][1]["event_type"], "build.finished");
    let staged = namespace.take_staged_events("session-events").unwrap();
    assert!(matches!(
        staged.last(),
        Some(AttemptControl::Wait { arms, mode: ansi_dispatch::WaitMode::All, deadline: Some(_), .. })
            if arms.len() == 2 && arms[1].fields()["branch"] == "main"
    ));

    // A delegated child returns its result to its parent: it cannot publish,
    // but it can end its turn on a wait.
    namespace
        .begin_events(
            "session-events",
            super::events::EventRunConfig {
                queue_item_id: "qi_child_1_docs".parse::<QueueItemId>().unwrap(),
                agent_slug: "docs".to_owned(),
                session_id: "session-events".to_owned(),
                trigger: Event {
                    id: "evt_child".to_owned(),
                    event_type: "session.message.requested".to_owned(),
                    source: "ansi".to_owned(),
                    payload: Map::new(),
                    idempotency_key: None,
                    caused_by: None,
                    session_id: Some("session-events".to_owned()),
                    run_id: None,
                    turn_id: None,
                    timestamp_ms: 43,
                    cursor: Some(2),
                },
                publishable,
                allow_publish: false,
                children: None,
                mail: None,
            },
        )
        .unwrap();
    assert!(matches!(
        client
            .invoke_action(
                &format!("{actor}/.actions/events/publish"),
                &ansi_ninep::ActionRequest {
                    key: None,
                    input: json!({"type": "docs.updated", "payload": {"file": "README.md"}}),
                },
            )
            .unwrap(),
        ansi_ninep::ActionReply::Refused { .. }
    ));
    assert!(matches!(
        client
            .invoke_action(
                &format!("{actor}/.actions/events/wait"),
                &ansi_ninep::ActionRequest {
                    key: None,
                    input: json!({"type": "docs.ack"}),
                },
            )
            .unwrap(),
        ansi_ninep::ActionReply::Sync { .. }
    ));
    namespace.clear_events("session-events").unwrap();
    assert!(
        namespace
            .take_staged_events("session-events")
            .unwrap()
            .is_empty()
    );
}

fn mailbox_reply(
    client: &mut ansi_ninep::Client,
    actor: &str,
    action: &str,
    input: Value,
) -> Result<Value, String> {
    match client
        .invoke_action(
            &format!("{actor}/.actions/{action}"),
            &ansi_ninep::ActionRequest { key: None, input },
        )
        .unwrap()
    {
        ansi_ninep::ActionReply::Sync { result, .. } => Ok(result),
        ansi_ninep::ActionReply::Refused { error, .. } => Err(error.message),
        other => panic!("unexpected reply: {other:?}"),
    }
}

#[test]
fn a_running_turn_reads_watches_and_acknowledges_its_mailbox() {
    use ansi_dispatch::{AttemptControl, QueueItemId};
    use serde_json::Map;
    use std::sync::Mutex;

    let namespace = namespace::Namespace::new().unwrap();
    let binding = namespace.binding("session-mail").unwrap();
    let actor = binding.as_str();
    let mut client = ansi_ninep::Client::attach(namespace.server.socket(), "").unwrap();
    let dispatch = Arc::new(Mutex::new(Dispatch::open_in_memory().unwrap()));
    let comment = |id: &str, issue: &str| {
        let mut dispatch = dispatch.lock().unwrap();
        dispatch
            .ingest_event(Event {
                id: id.to_owned(),
                event_type: "linear.Comment".to_owned(),
                source: "linear".to_owned(),
                payload: json!({"data": {"issueId": issue, "body": id}})
                    .as_object()
                    .unwrap()
                    .clone(),
                idempotency_key: Some(format!("delivery:{id}")),
                caused_by: None,
                session_id: None,
                run_id: None,
                turn_id: None,
                timestamp_ms: jiff::Timestamp::now().as_millisecond(),
                cursor: None,
            })
            .unwrap()
            .event
            .cursor
            .unwrap()
    };
    // One reply is already in the journal when the turn takes its input.
    let input_cursor = comment("before-the-turn", "REM-78");
    let reader = {
        let dispatch = Arc::clone(&dispatch);
        mailbox::MailReader::new(move |staged, removed, limit| {
            mailbox::read_mail(
                &dispatch.lock().unwrap(),
                "session-mail",
                staged,
                removed,
                limit,
            )
        })
    };
    namespace
        .begin_events(
            "session-mail",
            super::events::EventRunConfig {
                queue_item_id: "qi_evt_mail_docs".parse::<QueueItemId>().unwrap(),
                agent_slug: "docs".to_owned(),
                session_id: "session-mail".to_owned(),
                trigger: Event {
                    id: "evt_mail".to_owned(),
                    event_type: "session.message.requested".to_owned(),
                    source: "ansi".to_owned(),
                    payload: Map::new(),
                    idempotency_key: None,
                    caused_by: None,
                    session_id: Some("session-mail".to_owned()),
                    run_id: None,
                    turn_id: None,
                    timestamp_ms: 42,
                    cursor: Some(input_cursor),
                },
                publishable: BTreeMap::new(),
                allow_publish: true,
                children: None,
                mail: Some(reader),
            },
        )
        .unwrap();
    let read = |client: &mut ansi_ninep::Client, path: &str| {
        String::from_utf8(client.read(&format!("{actor}/mailbox/{path}")).unwrap()).unwrap()
    };
    for name in ["watch", "unwatch", "ack"] {
        let mode = client.mode(&format!("{actor}/mailbox/{name}")).unwrap();
        assert_eq!(mode & 0o777, 0o555);
    }
    assert!(read(&mut client, "help").contains("/mailbox/watch"));
    assert_eq!(read(&mut client, "pending"), "");

    // Nothing is watched yet, so a wait on the mailbox could never end.
    let refused = mailbox_reply(&mut client, actor, "events/wait", json!({"mail": true}));
    assert!(refused.unwrap_err().contains("/mailbox/watch"));

    let watch = json!({"type": "linear.Comment", "where": {"data.issueId": "REM-78"}});
    let staged = mailbox_reply(&mut client, actor, "mailbox/watch", watch.clone()).unwrap();
    let handle = staged["handle"].as_str().unwrap().to_owned();
    assert!(handle.starts_with("watch_"));
    assert!(
        mailbox_reply(&mut client, actor, "mailbox/watch", watch)
            .unwrap_err()
            .contains(&handle)
    );
    assert!(read(&mut client, "watches").contains("(staged)"));

    // The turn lists a reply that arrived after it started, and only that.
    assert_eq!(read(&mut client, "pending"), "");
    comment("after-the-turn-started", "REM-78");
    comment("another-issue", "REM-1");
    comment("a-second-reply", "REM-78");
    let pending = read(&mut client, "pending");
    let lines: Vec<&str> = pending.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("after-the-turn-started  linear.Comment  from linear  "));
    assert!(lines[1].starts_with("a-second-reply  "));
    // The footer counts what the listing shows.
    assert_eq!(
        namespace.mail_note("session-mail").unwrap().as_deref(),
        Some("mail 2")
    );
    let listed = client.list(&format!("{actor}/mailbox")).unwrap();
    assert!(listed.contains(&"after-the-turn-started".to_owned()));
    let message: Value =
        serde_json::from_str(&read(&mut client, "after-the-turn-started")).unwrap();
    assert_eq!(message["payload"]["data"]["body"], "after-the-turn-started");
    assert_eq!(message["watches"], json!([handle]));

    // Reading consumed nothing; an acknowledgement does, for this turn's
    // view at once and for the journal when the turn commits.
    assert_eq!(read(&mut client, "pending").lines().count(), 2);
    assert!(
        mailbox_reply(
            &mut client,
            actor,
            "mailbox/ack",
            json!({"id": "another-issue"})
        )
        .unwrap_err()
        .contains("no pending message")
    );
    let acked = mailbox_reply(
        &mut client,
        actor,
        "mailbox/ack",
        json!({"id": "after-the-turn-started"}),
    )
    .unwrap();
    assert_eq!(acked["pending"], 1);
    assert_eq!(
        namespace.mail_note("session-mail").unwrap().as_deref(),
        Some("mail 1")
    );
    assert!(read(&mut client, "pending").starts_with("a-second-reply  "));

    // With a watch in place the turn can park on its mailbox.
    let wait = mailbox_reply(&mut client, actor, "events/wait", json!({"mail": true})).unwrap();
    assert_eq!(wait["type"], "ansi.mailbox");

    let staged = namespace.take_staged_events("session-mail").unwrap();
    assert!(matches!(
        &staged[0],
        AttemptControl::Watch { handle: staged, arm, position: 0 }
            if staged == &handle && arm.event_type() == "linear.Comment"
    ));
    assert!(matches!(
        &staged[1],
        AttemptControl::Ack { event_ids, through: None, position: 1 }
            if event_ids == &["after-the-turn-started".to_owned()]
    ));
    assert!(matches!(
        &staged[2],
        AttemptControl::Wait { arms, position: 2, .. } if arms.len() == 1 && arms[0].is_mailbox()
    ));
    // Outside a turn there is no mailbox to read or change.
    assert_eq!(read(&mut client, "pending"), "");
    assert_eq!(namespace.mail_note("session-mail").unwrap(), None);
    assert!(
        mailbox_reply(
            &mut client,
            actor,
            "mailbox/ack",
            json!({"id": "a-second-reply"})
        )
        .unwrap_err()
        .contains("no active agent run")
    );
}

#[test]
fn a_watch_staged_and_removed_in_one_turn_leaves_nothing_to_commit() {
    use ansi_dispatch::QueueItemId;
    use serde_json::Map;
    use std::sync::Mutex;

    let namespace = namespace::Namespace::new().unwrap();
    let binding = namespace.binding("session-undo").unwrap();
    let actor = binding.as_str();
    let mut client = ansi_ninep::Client::attach(namespace.server.socket(), "").unwrap();
    let dispatch = Arc::new(Mutex::new(Dispatch::open_in_memory().unwrap()));
    let reader = mailbox::MailReader::new(move |staged, removed, limit| {
        mailbox::read_mail(
            &dispatch.lock().unwrap(),
            "session-undo",
            staged,
            removed,
            limit,
        )
    });
    namespace
        .begin_events(
            "session-undo",
            super::events::EventRunConfig {
                queue_item_id: "qi_evt_undo_docs".parse::<QueueItemId>().unwrap(),
                agent_slug: "docs".to_owned(),
                session_id: "session-undo".to_owned(),
                trigger: Event {
                    id: "evt_undo".to_owned(),
                    event_type: "session.message.requested".to_owned(),
                    source: "ansi".to_owned(),
                    payload: Map::new(),
                    idempotency_key: None,
                    caused_by: None,
                    session_id: Some("session-undo".to_owned()),
                    run_id: None,
                    turn_id: None,
                    timestamp_ms: 42,
                    cursor: Some(0),
                },
                publishable: BTreeMap::new(),
                allow_publish: true,
                children: None,
                mail: Some(reader),
            },
        )
        .unwrap();
    for refused in [
        json!({"type": "runtime.wait.matched"}),
        json!({"type": "ansi.mailbox"}),
        json!({"type": "note.posted", "where": {"body": {"glob": 3}}}),
    ] {
        assert!(mailbox_reply(&mut client, actor, "mailbox/watch", refused).is_err());
    }
    let staged = mailbox_reply(
        &mut client,
        actor,
        "mailbox/watch",
        json!({"type": "note.posted"}),
    )
    .unwrap();
    let handle = staged["handle"].clone();
    // A watch is not a wait: /events/cancel points at the right command.
    assert!(
        mailbox_reply(
            &mut client,
            actor,
            "events/cancel",
            json!({"handle": handle})
        )
        .unwrap_err()
        .contains("/mailbox/unwatch")
    );
    mailbox_reply(&mut client, actor, "mailbox/unwatch", json!({"id": handle})).unwrap();
    assert!(
        mailbox_reply(&mut client, actor, "mailbox/unwatch", json!({"id": handle}))
            .unwrap_err()
            .contains("no watch")
    );
    assert!(
        namespace
            .take_staged_events("session-undo")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_long_mailbox_is_shown_up_to_a_bound_and_says_there_is_more() {
    use ansi_dispatch::QueueItemId;
    use serde_json::Map;
    use std::sync::Mutex;

    let namespace = namespace::Namespace::new().unwrap();
    let binding = namespace.binding("session-long").unwrap();
    let actor = binding.as_str();
    let mut client = ansi_ninep::Client::attach(namespace.server.socket(), "").unwrap();
    let dispatch = Arc::new(Mutex::new(Dispatch::open_in_memory().unwrap()));
    let reader = {
        let dispatch = Arc::clone(&dispatch);
        mailbox::MailReader::new(move |staged, removed, limit| {
            mailbox::read_mail(
                &dispatch.lock().unwrap(),
                "session-long",
                staged,
                removed,
                limit,
            )
        })
    };
    namespace
        .begin_events(
            "session-long",
            super::events::EventRunConfig {
                queue_item_id: "qi_evt_long_docs".parse::<QueueItemId>().unwrap(),
                agent_slug: "docs".to_owned(),
                session_id: "session-long".to_owned(),
                trigger: Event {
                    id: "evt_long".to_owned(),
                    event_type: "session.message.requested".to_owned(),
                    source: "ansi".to_owned(),
                    payload: Map::new(),
                    idempotency_key: None,
                    caused_by: None,
                    session_id: Some("session-long".to_owned()),
                    run_id: None,
                    turn_id: None,
                    timestamp_ms: 42,
                    cursor: Some(0),
                },
                publishable: BTreeMap::new(),
                allow_publish: true,
                children: None,
                mail: Some(reader),
            },
        )
        .unwrap();
    mailbox_reply(
        &mut client,
        actor,
        "mailbox/watch",
        json!({"type": "note.posted"}),
    )
    .unwrap();
    for index in 0..53 {
        dispatch
            .lock()
            .unwrap()
            .ingest_event(Event {
                id: format!("note-{index:02}"),
                event_type: "note.posted".to_owned(),
                source: "external".to_owned(),
                payload: Map::new(),
                idempotency_key: Some(format!("note:{index}")),
                caused_by: None,
                session_id: None,
                run_id: None,
                turn_id: None,
                timestamp_ms: jiff::Timestamp::now().as_millisecond(),
                cursor: None,
            })
            .unwrap();
    }
    let pending =
        String::from_utf8(client.read(&format!("{actor}/mailbox/pending")).unwrap()).unwrap();
    let lines: Vec<&str> = pending.lines().collect();
    assert_eq!(lines.len(), 51);
    assert!(lines[0].starts_with("note-00  "));
    assert!(lines[49].starts_with("note-49  "));
    assert_eq!(lines[50], "... and more; acknowledge some to see them");
    assert_eq!(
        namespace.mail_note("session-long").unwrap().as_deref(),
        Some("mail 50+")
    );
    // Acknowledging through the last one shown brings the rest into view.
    let acked = mailbox_reply(
        &mut client,
        actor,
        "mailbox/ack",
        json!({"through": "note-49"}),
    )
    .unwrap();
    assert_eq!(acked["pending"], 3);
    let pending =
        String::from_utf8(client.read(&format!("{actor}/mailbox/pending")).unwrap()).unwrap();
    assert_eq!(pending.lines().count(), 3);
    assert!(pending.starts_with("note-50  "));
    assert_eq!(
        namespace.mail_note("session-long").unwrap().as_deref(),
        Some("mail 3")
    );
    namespace.clear_events("session-long").unwrap();
}
