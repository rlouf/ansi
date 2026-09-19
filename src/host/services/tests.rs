#![cfg(test)]
use super::web::WebSearch;
use super::*;
use ansi_agent::WebSearchConfig;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

#[test]
fn now_is_read_only_and_refreshes_on_open() {
    let directory = tempfile::tempdir().unwrap();
    let namespace = namespace::Namespace::shared(&directory.path().join("ansi.sqlite")).unwrap();
    let binding = namespace.binding("clock-test").unwrap();
    let mut client = ansi_ninep::Client::connect(namespace.server.socket(), &binding).unwrap();
    let before = chrono::Utc::now();
    let fid = client.open_for_reading("now").unwrap();
    let first = client.read_fid_at(&fid, 0).unwrap();
    let after = chrono::Utc::now();
    let timestamp = String::from_utf8(first.clone()).unwrap();
    assert!(timestamp.ends_with("Z\n"));
    let timestamp = chrono::DateTime::parse_from_rfc3339(timestamp.trim()).unwrap();
    assert!(timestamp >= before && timestamp <= after);
    std::thread::sleep(Duration::from_millis(2));
    assert_eq!(client.read_fid_at(&fid, 0).unwrap(), first);
    assert_eq!(client.read_fid_at(&fid, 10).unwrap(), first[10..]);
    client.close(fid).unwrap();
    let next = String::from_utf8(client.read("now").unwrap()).unwrap();
    let next = chrono::DateTime::parse_from_rfc3339(next.trim()).unwrap();
    assert!(next > timestamp);
    assert!(client.call("now", b"change the clock\n").is_err());
}

fn context(database: PathBuf, port: u16) -> (Context, Arc<dyn Operation>) {
    (
        Context {
            session: "session-1".into(),
            run: "run-1".into(),
            database,
            sink: None,
        },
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
fn make_service((context, operation): (Context, Arc<dyn Operation>)) -> JournaledService {
    JournaledService::new("web/search".into(), context, operation)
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
                event_type: Some(ADMITTED.into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 1, "admission must be durable before HTTP");
        let body = r#"{"output":"Found one","results":[{"url":"https://example.test","title":"A result"}]}"#;
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    });
    let context = context(database.clone(), port);
    let service = make_service(context.clone());
    let input = json!({"query":"9P"});
    let call = service.call("first", input.clone()).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let until = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let dispatch = Dispatch::open(&database).unwrap();
            if dispatch
                .get_event(&format!("{FINISHED}:{}", call.id()))
                .unwrap()
                .is_some()
            {
                break;
            }
            assert!(std::time::Instant::now() < until);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    worker.join().unwrap();
    assert!(Arc::ptr_eq(
        &call,
        &service.call("first", input.clone()).unwrap()
    ));
    assert_eq!(
        service
            .call("first", json!({"query":"different"}))
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    drop(service);
    let service = make_service(context);
    let recovered = service.call("first", input).unwrap();
    assert_eq!(call.id(), recovered.id());
    let dispatch = Dispatch::open(&database).unwrap();
    let event = dispatch
        .get_event(&format!("{FINISHED}:{}", call.id()))
        .unwrap()
        .unwrap();
    let id = event.payload["result_id"].as_str().unwrap();
    let result = dispatch.trace_object(id).unwrap().unwrap();
    assert_eq!(result.data["result"]["ok"], true);
}

#[test]
fn invalid_input_and_unavailable_authority_admit_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let context = context(directory.path().join("db"), 1);
    let service = make_service(context.clone());
    for input in [
        json!({"query":""}),
        json!({"query":"q","actor":"someone"}),
        json!({"query":"q","limit":0}),
    ] {
        assert!(service.call("id", input).is_err());
    }
    service.configure(None);
    assert_eq!(
        service
            .call("id", json!({"query":"q"}))
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(!context.0.database.exists());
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
            .get_event(&format!("{FINISHED}:{}", invocation.id()))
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
    let (context, _operation) = context(directory.path().join("db"), 1);
    let echo = Arc::new(Echo(std::sync::atomic::AtomicUsize::new(0)));
    let service = Arc::new(JournaledService::new(
        "test/echo".into(),
        context.clone(),
        echo.clone(),
    ));
    let mut workers = Vec::new();
    for _attempt in 0..8 {
        let service = Arc::clone(&service);
        workers.push(std::thread::spawn(move || {
            service
                .call("same-key", json!({"message":"hello"}))
                .unwrap()
        }));
    }
    let invocation = workers.pop().unwrap().join().unwrap();
    for worker in workers {
        assert!(Arc::ptr_eq(&invocation, &worker.join().unwrap()));
    }
    let event = completed(&context, &invocation);
    assert_eq!(event.payload["state"], "succeeded");
    assert_eq!(echo.0.load(Ordering::SeqCst), 1);
    let dispatch = Dispatch::open(&context.database).unwrap();
    let result = dispatch
        .trace_object(event.payload["result_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(result.data["result"], json!({"message":"hello"}));
    let other = JournaledService::new("test/other".into(), context.clone(), echo.clone())
        .call("same-key", json!({"message":"hello"}))
        .unwrap();
    assert_ne!(invocation.id(), other.id());
    completed(&context, &other);
    let mut peer = context.clone();
    peer.session = "peer".into();
    let other = JournaledService::new("test/echo".into(), peer.clone(), echo.clone())
        .call("same-key", json!({"message":"hello"}))
        .unwrap();
    assert_ne!(invocation.id(), other.id());
    completed(&peer, &other);
}

#[test]
fn unfinished_admission_recovers_as_unknown_without_executing() {
    let directory = tempfile::tempdir().unwrap();
    let (context, _operation) = context(directory.path().join("db"), 1);
    let input = json!({"message":"hello"});
    let key = "interrupted";
    let name = "test/echo";
    let id = blake3::hash(&serde_json::to_vec(&json!([context.session, name, key])).unwrap())
        .to_hex()
        .to_string();
    let (input_id, object) = object("input", input.clone()).unwrap();
    context.persist(&input_id, object).unwrap();
    context
        .record(
            ADMITTED,
            &id,
            json!({"tool":name,"invocation":id,"key":key,"input_id":input_id}),
            None,
        )
        .unwrap();
    let echo = Arc::new(Echo(std::sync::atomic::AtomicUsize::new(0)));
    let service = JournaledService::new(name.into(), context.clone(), echo.clone());
    let invocation = service.call(key, input).unwrap();
    let event = completed(&context, &invocation);
    assert_eq!(event.payload["state"], "unknown");
    assert_eq!(echo.0.load(Ordering::SeqCst), 0);
}
