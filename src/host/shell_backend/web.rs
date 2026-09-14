//! Reuses the web client behind host-bound, journaled filesystem invocations.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ansi_agent::{AbortReason, AbortSignal, WebSearchClient, WebSearchConfig};
use ansi_dispatch::Dispatch;
use ansi_journal::{DraftEvent, Event};
use ansi_ninep::{Invocation, Service};
use ansi_substrate::Object;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::runtime::AgentEventSink;

const TOOL: &str = "web/search";
const ADMITTED: &str = "ansi.filesystem.tool.admitted";
const FINISHED: &str = "ansi.filesystem.tool.finished";

#[derive(Clone)]
pub(in crate::host) struct WebContext {
    pub(in crate::host) config: WebSearchConfig,
    pub(in crate::host) session: String,
    pub(in crate::host) run: String,
    pub(in crate::host) database: PathBuf,
    pub(in crate::host) sink: Option<AgentEventSink>,
}

pub(super) struct WebService {
    context: Mutex<Option<WebContext>>,
    calls: Mutex<BTreeMap<String, Arc<Invocation>>>,
}

impl WebService {
    pub(super) fn new(context: WebContext) -> Self {
        Self {
            context: Mutex::new(Some(context)),
            calls: Mutex::default(),
        }
    }

    pub(super) fn configure(&self, context: Option<WebContext>) {
        *self
            .context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = context;
    }
}

impl Drop for WebService {
    fn drop(&mut self) {
        for invocation in self
            .calls
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            invocation.cancellation().store(true, Ordering::SeqCst);
        }
    }
}

impl Service for WebService {
    fn help(&self) -> String {
        "Search the web using ANSI's existing authenticated web client.\n\nRead input.schema.json for arguments. Opening call has no effects. Write one complete JSON line, then read the invocation path from the same handle:\n\nexec 3<> /tools/web/search/call\nprintf '%s\\n' '{\"id\":\"search-1\",\"input\":{\"query\":\"Rust 9P servers\"}}' >&3\nread -r invocation <&3\nexec 3>&-\njq '.metadata.sources' \"$invocation/result\"\n\nReuse the same id and input to recover a receipt without repeating the search. A different input with the same id is rejected. Each invocation contains input, status, result, and ctl. result blocks until completion; cancelling a read does not cancel the search. Write cancel followed by a newline to ctl to request cancellation. Inputs and results are retained in ANSI's journal and object store. After a runtime interruption, unfinished calls report an unknown outcome and are never replayed automatically.\n".into()
    }

    fn schema(&self) -> Value {
        json!({"type":"object","required":["query"],"additionalProperties":false,"properties":{
            "query":{"type":"string","minLength":1,"maxLength":16000},
            "domains":{"type":"array","items":{"type":"string"}},
            "recency":{"type":"integer","minimum":0},
            "limit":{"type":"integer","minimum":1,"maximum":20}
        }})
    }

    fn call(&self, key: &str, input: Value) -> io::Result<Arc<Invocation>> {
        validate(&input)?;
        let context = self
            .context
            .lock()
            .map_err(poison)?
            .clone()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "web search is unavailable for this turn",
                )
            })?;
        let mut calls = self.calls.lock().map_err(poison)?;
        let id = blake3::hash(serde_json::to_vec(&json!([context.session, TOOL, key]))?.as_slice())
            .to_hex()
            .to_string();
        let (input_id, object) = object("input", input.clone())?;
        if let Some(invocation) = calls.get(&id) {
            let dispatch = Dispatch::open(&context.database).map_err(poison)?;
            let event = dispatch
                .get_event(&format!("{ADMITTED}:{id}"))
                .map_err(poison)?
                .ok_or_else(|| io::Error::other("admission is missing from the journal"))?;
            same_input(&event, &input_id)?;
            return Ok(Arc::clone(invocation));
        }
        if calls.len() >= 128 {
            return Err(io::Error::other(
                "this session has reached its retained invocation limit",
            ));
        }
        let invocation = Arc::new(Invocation::new(id.clone(), input.clone()));
        let dispatch = Dispatch::open(&context.database).map_err(poison)?;
        if let Some(event) = dispatch
            .get_event(&format!("{ADMITTED}:{id}"))
            .map_err(poison)?
        {
            same_input(&event, &input_id)?;
            if let Some(event) = dispatch
                .get_event(&format!("{FINISHED}:{id}"))
                .map_err(poison)?
            {
                let result_id = event
                    .payload
                    .get("result_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| io::Error::other("missing retained result address"))?;
                let object = dispatch
                    .trace_object(result_id)
                    .map_err(poison)?
                    .ok_or_else(|| io::Error::other("missing retained result object"))?;
                let result = object
                    .data
                    .get("result")
                    .cloned()
                    .ok_or_else(|| io::Error::other("invalid result object"))?;
                let state = event
                    .payload
                    .get("state")
                    .and_then(Value::as_str)
                    .ok_or_else(|| io::Error::other("missing terminal state"))?;
                invocation.finish(result, state);
            } else {
                finish(
                    &context,
                    &invocation,
                    failure(
                        "outcome-unknown",
                        "The runtime stopped after admission. This search was not replayed.",
                    ),
                    "unknown",
                )?;
            }
        } else {
            context.persist(&input_id, object)?;
            context.record(
                ADMITTED,
                &id,
                json!({"tool":TOOL,"invocation":id,"key":key,"input_id":input_id}),
                None,
            )?;
            let call = Arc::clone(&invocation);
            let worker = context.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("ansi-web-search".into())
                .spawn(move || execute(worker, call, input))
            {
                finish(
                    &context,
                    &invocation,
                    failure("worker-unavailable", &error.to_string()),
                    "failed",
                )?;
            }
        }
        calls.insert(id, Arc::clone(&invocation));
        Ok(invocation)
    }
}

fn same_input(event: &Event, input_id: &str) -> io::Result<()> {
    if event.payload.get("input_id").and_then(Value::as_str) != Some(input_id) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "idempotency key already names a different input",
        ));
    }
    Ok(())
}

fn execute(context: WebContext, invocation: Arc<Invocation>, input: Value) {
    let cancellation = invocation.cancellation();
    let result = (|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let client = WebSearchClient::new(context.config.clone()).map_err(poison)?;
        let params = input
            .as_object()
            .ok_or_else(|| io::Error::other("invalid input"))?;
        runtime
            .block_on(client.execute(params, &Cancelled(cancellation)))
            .map(Value::Object)
            .map_err(poison)
    })();
    let result = match result {
        Ok(result) => result,
        Err(error) => failure("web-search-failed", &error.to_string()),
    };
    let state = if result.get("ok").and_then(Value::as_bool) == Some(true) {
        "succeeded"
    } else if invocation.cancellation().load(Ordering::SeqCst) {
        "cancelled"
    } else {
        "failed"
    };
    if let Err(error) = finish(&context, &invocation, result, state) {
        invocation.finish(failure("persistence-failed", &error.to_string()), "unknown");
    }
}

struct Cancelled(Arc<AtomicBool>);
impl AbortSignal for Cancelled {
    fn reason(&self) -> Option<AbortReason> {
        if self.0.load(Ordering::SeqCst) {
            Some(AbortReason::Cancelled)
        } else {
            None
        }
    }
}

fn finish(
    context: &WebContext,
    invocation: &Invocation,
    result: Value,
    state: &str,
) -> io::Result<()> {
    let (result_id, object) = object("result", result.clone())?;
    context.persist(&result_id, object)?;
    context.record(
        FINISHED,
        invocation.id(),
        json!({"tool":TOOL,"invocation":invocation.id(),"state":state,"result_id":result_id}),
        Some(format!("{ADMITTED}:{}", invocation.id())),
    )?;
    invocation.finish(result, state);
    Ok(())
}

impl WebContext {
    fn persist(&self, id: &str, object: Object) -> io::Result<()> {
        if let Some(sink) = &self.sink {
            return sink
                .record_trace(&ansi_agent::TraceBatch {
                    objects: vec![ansi_agent::AddressedObject {
                        id: id.to_owned(),
                        object,
                    }],
                    derivations: Vec::new(),
                })
                .map_err(poison);
        }
        Dispatch::open(&self.database)
            .map_err(poison)?
            .persist_trace(&[(id, &object)], &[])
            .map_err(poison)
    }

    fn record(
        &self,
        kind: &str,
        id: &str,
        payload: Value,
        caused_by: Option<String>,
    ) -> io::Result<()> {
        let id = format!("{kind}:{id}");
        let draft = DraftEvent {
            event_type: kind.into(),
            source: "ansi:filesystem".into(),
            payload: payload
                .as_object()
                .cloned()
                .ok_or_else(|| io::Error::other("invalid event payload"))?,
            idempotency_key: Some(id.clone()),
            caused_by,
            session_id: Some(self.session.clone()),
            run_id: Some(self.run.clone()),
            turn_id: None,
        };
        if let Some(sink) = &self.sink {
            sink.record(&id, &draft).map_err(poison)?;
            return Ok(());
        }
        let event = Event::from_draft(&id, chrono::Utc::now().timestamp_millis(), draft);
        Dispatch::open(&self.database)
            .map_err(poison)?
            .append_trusted_event(event)
            .map_err(poison)?;
        Ok(())
    }
}

fn object(kind: &str, value: Value) -> io::Result<(String, Object)> {
    let mut data = serde_json::Map::new();
    data.insert(kind.into(), value);
    let object = Object {
        kind: format!("tool-{kind}"),
        schema: "ansi.filesystem.tool.v1".into(),
        data,
        links: Vec::new(),
    };
    Ok((
        object.content_address().map_err(poison)?.to_string(),
        object,
    ))
}

fn failure(code: &str, message: &str) -> Value {
    json!({"ok":false,"error":{"code":code,"message":message}})
}
fn poison(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchInput {
    query: String,
    domains: Option<Vec<String>>,
    recency: Option<u64>,
    limit: Option<u8>,
}

fn validate(value: &Value) -> io::Result<()> {
    let SearchInput {
        query,
        domains: _domains,
        recency: _recency,
        limit,
    } = serde_json::from_value(value.clone())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if query.trim().is_empty()
        || query.chars().count() > 16000
        || limit.is_some_and(|limit| !(1..=20).contains(&limit))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid query or source limit",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    fn context(database: PathBuf, port: u16) -> WebContext {
        WebContext {
            config: WebSearchConfig::from_responses_endpoint(
                &format!("http://127.0.0.1:{port}/responses"),
                "test",
                "session-1",
            )
            .unwrap(),
            session: "session-1".into(),
            run: "run-1".into(),
            database,
            sink: None,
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
                    event_type: Some(ADMITTED.into()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(events.len(), 1, "admission must be durable before HTTP");
            let body = r#"{"output":"Found one","results":[{"url":"https://example.test","title":"A result"}]}"#;
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        });
        let context = context(database.clone(), port);
        let service = WebService::new(context.clone());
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
        let service = WebService::new(context);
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
        let service = WebService::new(context.clone());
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
        assert!(!context.database.exists());
    }
}
