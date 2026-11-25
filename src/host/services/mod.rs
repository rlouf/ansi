//! Owns admission, execution, cancellation, and retention for mounted operations.

pub(in crate::host) mod bins;
pub(in crate::host) mod context;
pub(in crate::host) mod events;
pub(in crate::host) mod evidence;
pub mod mcp;
pub(in crate::host) mod namespace;
mod tests;
pub(super) mod web;

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ansi_dispatch::Dispatch;
use ansi_journal::{DraftEvent, Event};
use ansi_ninep::{Invocation, Service};
use ansi_substrate::Object;

use serde_json::{Value, json};

use super::runtime::AgentEventSink;

const ADMITTED: &str = "ansi.filesystem.tool.admitted";
const FINISHED: &str = "ansi.filesystem.tool.finished";

/// Identifies a service invocation's conversation and durable store.
#[derive(Clone)]
pub struct Context {
    pub(in crate::host) session: String,
    pub(in crate::host) run: String,
    pub(in crate::host) database: PathBuf,
    pub(in crate::host) sink: Option<AgentEventSink>,
}

/// Retains service invocations in the journal and exposes them to filesystem transports.
pub struct JournaledService {
    name: String,
    context: Mutex<Option<(Context, Arc<dyn Operation>)>>,
    calls: Mutex<BTreeMap<String, Arc<Invocation>>>,
}

impl JournaledService {
    /// Creates a mounted service with session-scoped idempotency and durable results.
    pub fn for_session(
        name: String,
        session: String,
        run: String,
        database: PathBuf,
        operation: Arc<dyn Operation>,
    ) -> Self {
        Self::new(
            name,
            Context {
                session,
                run,
                database,
                sink: None,
            },
            operation,
        )
    }

    pub(super) fn new(name: String, context: Context, operation: Arc<dyn Operation>) -> Self {
        Self {
            name,
            context: Mutex::new(Some((context, operation))),
            calls: Mutex::default(),
        }
    }

    pub(super) fn configure(&self, context: Option<(Context, Arc<dyn Operation>)>) {
        *self
            .context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = context;
    }
}

impl Drop for JournaledService {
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

impl Service for JournaledService {
    fn help(&self) -> String {
        let context = self
            .context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match context.as_ref() {
            Some((_context, operation)) => operation.help(),
            None => "This operation is unavailable.\n".into(),
        }
    }

    fn schema(&self) -> Value {
        let context = self
            .context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match context.as_ref() {
            Some((_context, operation)) => operation.schema(),
            None => json!(false),
        }
    }

    fn call(&self, key: &str, input: Value) -> io::Result<Arc<Invocation>> {
        let (context, operation) =
            self.context
                .lock()
                .map_err(poison)?
                .clone()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "operation is unavailable for this turn",
                    )
                })?;
        operation.validate(&input)?;
        let mut calls = self.calls.lock().map_err(poison)?;
        let id =
            blake3::hash(serde_json::to_vec(&json!([context.session, self.name, key]))?.as_slice())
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
                    &self.name,
                    &invocation,
                    failure(
                        "outcome-unknown",
                        "The runtime stopped after admission. This invocation was not replayed.",
                    ),
                    "unknown",
                )?;
            }
        } else {
            context.persist(&input_id, object)?;
            context.record(
                ADMITTED,
                &id,
                json!({"tool":self.name,"invocation":id,"key":key,"input_id":input_id}),
                None,
            )?;
            let call = Arc::clone(&invocation);
            let worker = context.clone();
            let name = self.name.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("ansi-tool".into())
                .spawn(move || execute(worker, name, operation, call, input))
            {
                finish(
                    &context,
                    &self.name,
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

/// Defines execution independently of filesystem transport and invocation persistence.
pub trait Operation: Send + Sync {
    /// Returns operation discovery text.
    fn help(&self) -> String;
    /// Returns the JSON input schema.
    fn schema(&self) -> Value;
    /// Checks input before durable admission.
    ///
    /// # Errors
    /// Returns an error for locally invalid input.
    fn validate(&self, input: &Value) -> io::Result<()>;
    /// Executes on a dedicated worker after durable admission.
    ///
    /// # Errors
    /// Returns an error when execution cannot produce an outcome.
    fn execute(&self, input: Value, cancellation: Arc<AtomicBool>) -> io::Result<Outcome>;
}

/// Carries retained output and the invocation terminal state.
pub enum Outcome {
    /// Contains successful output.
    Succeeded(Value),
    /// Contains service error output.
    Failed(Value),
    /// Contains cancellation output.
    Cancelled(Value),
}

impl Outcome {
    fn parts(self) -> (Value, &'static str) {
        match self {
            Self::Succeeded(value) => (value, "succeeded"),
            Self::Failed(value) => (value, "failed"),
            Self::Cancelled(value) => (value, "cancelled"),
        }
    }
}

fn execute(
    context: Context,
    name: String,
    operation: Arc<dyn Operation>,
    invocation: Arc<Invocation>,
    input: Value,
) {
    let cancellation = invocation.cancellation();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        operation.execute(input, cancellation.clone())
    }));
    let result = match result {
        Ok(result) => result,
        Err(_panic) => Err(io::Error::other("tool worker panicked")),
    };
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            let value = failure("execution-failed", &error.to_string());
            if cancellation.load(Ordering::SeqCst) {
                Outcome::Cancelled(value)
            } else {
                Outcome::Failed(value)
            }
        }
    };
    let (result, state) = outcome.parts();
    if let Err(error) = finish(&context, &name, &invocation, result, state) {
        invocation.finish(failure("persistence-failed", &error.to_string()), "unknown");
    }
}

fn finish(
    context: &Context,
    name: &str,
    invocation: &Invocation,
    result: Value,
    state: &str,
) -> io::Result<()> {
    let (result_id, object) = object("result", result.clone())?;
    context.persist(&result_id, object)?;
    context.record(
        FINISHED,
        invocation.id(),
        json!({"tool":name,"invocation":invocation.id(),"state":state,"result_id":result_id}),
        Some(format!("{ADMITTED}:{}", invocation.id())),
    )?;
    invocation.finish(result, state);
    Ok(())
}

impl Context {
    /// Creates context for calls recorded directly in the durable store.
    pub fn new(session: String, run: String, database: PathBuf) -> Self {
        Self {
            session,
            run,
            database,
            sink: None,
        }
    }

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
pub(super) fn poison(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}
