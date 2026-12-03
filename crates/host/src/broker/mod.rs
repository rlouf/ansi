//! Host action broker: schema validation, durable admission, idempotent
//! recovery, worker execution, and canonical journaling.
//!
//! All external tool surfaces — `/tools/<group>/<name>` executables via
//! `ansi-invoke` and `/.actions/<group>/<name>` 9P endpoints — route through
//! [`ActionBroker`] so validation, idempotency, crash recovery, and journaled
//! audit history share one boundary.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use ansi_action::{ActionError, ActionErrorCode, ActionSpec, InvocationState, validate_input};
use ansi_dispatch::Dispatch;
use ansi_journal::{DraftEvent, Event};
use ansi_ninep::{Action, ActionOutcome, Invocation};
use ansi_substrate::Object;
use serde_json::{Map, Value, json};

use crate::runtime::AgentEventSink;

/// Journal event emitted when an action is durably admitted.
pub(crate) const ACTION_ADMITTED: &str = "ansi.action.admitted";
/// Journal event emitted when an admitted action reaches a terminal state.
pub(crate) const ACTION_FINISHED: &str = "ansi.action.finished";

/// Trusted execution context supplied by the host runtime (never guest-asserted).
#[derive(Clone)]
pub(crate) struct ActionContext {
    /// Authenticated actor identity (for example `p-<uuid>`).
    pub(crate) actor: String,
    /// Owning session identifier.
    pub(crate) session: String,
    /// Current run identifier.
    pub(crate) run: String,
    /// Durable dispatch SQLite path.
    pub(crate) database: PathBuf,
    /// Optional event sink routing writes through the runtime actor mailbox.
    pub(crate) sink: Option<AgentEventSink>,
}

/// Outcome returned by [`ActionHandler::execute`].
pub(crate) enum ActionExecutionResult {
    /// Action succeeded with structured output.
    Succeeded(Value),
    /// Action failed with structured diagnostics.
    Failed(Value),
    /// Action was cancelled before completion.
    Cancelled(Value),
}

/// Concrete asynchronous implementation behind one mounted external tool.
pub(crate) trait ActionHandler: Send + Sync {
    /// Returns the descriptor for this action.
    fn spec(&self) -> ActionSpec;

    /// Executes the validated action on a worker thread.
    ///
    /// # Errors
    ///
    /// Returns an I/O error only on fatal host failure.
    fn execute(
        &self,
        ctx: &ActionContext,
        input: Value,
        cancellation: Arc<AtomicBool>,
    ) -> io::Result<ActionExecutionResult>;
}

/// Key scoping retained invocations strictly to one `(session, action_id)`.
type ScopeKey = (String, String);

/// Centralized validation, durable admission, recovery, and journaling broker
/// for all actions mounted in a namespace.
#[derive(Default)]
pub(crate) struct ActionBroker {
    /// Serializes durable admission and idempotency checks; never held during
    /// external execution.
    admission_lock: Mutex<()>,
    /// Retained async invocations scoped by `(session, action_id) -> (invocation_id -> Invocation)`.
    invocations: Mutex<BTreeMap<ScopeKey, BTreeMap<String, Arc<Invocation>>>>,
}

impl ActionBroker {
    /// Creates an empty action broker.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Looks up one retained invocation strictly within `(session, action_id)`.
    #[must_use]
    pub(crate) fn invocation(
        &self,
        session: &str,
        action_id: &str,
        invocation_id: &str,
    ) -> Option<Arc<Invocation>> {
        self.invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(session.to_owned(), action_id.to_owned()))
            .and_then(|map| map.get(invocation_id))
            .cloned()
    }

    /// Lists retained invocations strictly within `(session, action_id)`.
    #[must_use]
    pub(crate) fn invocations(&self, session: &str, action_id: &str) -> Vec<Arc<Invocation>> {
        self.invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(session.to_owned(), action_id.to_owned()))
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default()
    }

    fn insert_invocation(&self, session: &str, action_id: &str, invocation: Arc<Invocation>) {
        self.invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((session.to_owned(), action_id.to_owned()))
            .or_default()
            .insert(invocation.id().to_owned(), invocation);
    }

    /// Wraps `handler` as an [`ansi_ninep::Action`] bound to trusted `ctx`.
    #[must_use]
    pub(crate) fn wrap_action(
        self: &Arc<Self>,
        ctx: ActionContext,
        handler: Arc<dyn ActionHandler>,
    ) -> Arc<dyn Action> {
        Arc::new(BrokeredAction {
            broker: Arc::clone(self),
            ctx,
            handler,
        })
    }

    /// Validates input, records durable admission, and spawns worker execution.
    ///
    /// # Errors
    ///
    /// Returns an I/O error only on fatal journal or thread-spawn failure.
    pub(crate) fn submit(
        self: &Arc<Self>,
        ctx: &ActionContext,
        handler: &Arc<dyn ActionHandler>,
        key: Option<&str>,
        input: Value,
    ) -> io::Result<ActionOutcome> {
        let spec = handler.spec();

        let admission_guard = self
            .admission_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if let Err(err) = validate_input(&spec.input_schema, &input) {
            return Ok(ActionOutcome::Refused(err));
        }

        let (input_id, input_object) = make_object("input", input.clone())?;
        let key_str = key
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let invocation_id = blake3::hash(
            serde_json::to_vec(&json!([ctx.session, spec.id.as_str(), key_str]))
                .map_err(io::Error::other)?
                .as_slice(),
        )
        .to_hex()
        .to_string();

        if let Some(recovered) = self.try_recover_async(ctx, &spec, &invocation_id, &input_id)? {
            return Ok(recovered);
        }

        let descriptor_hash = spec
            .content_address()
            .map(|h| h.to_string())
            .unwrap_or_else(|_| "unknown".to_owned());

        let invocation = Arc::new(Invocation::new(invocation_id.clone(), input.clone()));
        let resource_path = format!("{}/{invocation_id}", spec.id.protocol_path());
        ctx.persist(&input_id, input_object)?;
        ctx.record(
            ACTION_ADMITTED,
            &invocation_id,
            json!({
                "action": spec.id.as_str(),
                "descriptor_hash": descriptor_hash,
                "actor": ctx.actor,
                "invocation": invocation_id,
                "key": key_str,
                "input_id": input_id,
                "resource_path": resource_path,
            }),
            None,
        )?;
        self.insert_invocation(&ctx.session, spec.id.as_str(), Arc::clone(&invocation));
        drop(admission_guard);

        self.spawn_worker(
            ctx.clone(),
            Arc::clone(handler),
            spec,
            Arc::clone(&invocation),
            input,
        );
        Ok(ActionOutcome::Async {
            invocation,
            state: InvocationState::Running,
            resource_path: Some(resource_path),
        })
    }

    fn try_recover_async(
        &self,
        ctx: &ActionContext,
        spec: &ActionSpec,
        invocation_id: &str,
        input_id: &str,
    ) -> io::Result<Option<ActionOutcome>> {
        let resource_path = format!("{}/{invocation_id}", spec.id.protocol_path());
        if let Some(existing) = self.invocation(&ctx.session, spec.id.as_str(), invocation_id) {
            let dispatch = Dispatch::open(&ctx.database).map_err(io::Error::other)?;
            if let Some(event) = dispatch
                .get_event(&format!("{ACTION_ADMITTED}:{invocation_id}"))
                .map_err(io::Error::other)?
                && event.payload.get("input_id").and_then(Value::as_str) != Some(input_id)
            {
                return Ok(Some(ActionOutcome::Refused(ActionError::new(
                    ActionErrorCode::KeyConflict,
                    "idempotency key already names a different input",
                    false,
                ))));
            }
            return Ok(Some(ActionOutcome::Async {
                invocation: existing,
                state: InvocationState::Running,
                resource_path: Some(resource_path),
            }));
        }

        let dispatch = Dispatch::open(&ctx.database).map_err(io::Error::other)?;
        let Some(admitted) = dispatch
            .get_event(&format!("{ACTION_ADMITTED}:{invocation_id}"))
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        if admitted.payload.get("input_id").and_then(Value::as_str) != Some(input_id) {
            return Ok(Some(ActionOutcome::Refused(ActionError::new(
                ActionErrorCode::KeyConflict,
                "idempotency key already names a different input",
                false,
            ))));
        }

        let invocation = Arc::new(Invocation::new(invocation_id.to_owned(), Value::Null));
        if let Some(finished) = dispatch
            .get_event(&format!("{ACTION_FINISHED}:{invocation_id}"))
            .map_err(io::Error::other)?
        {
            let state = finished
                .payload
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let result = finished
                .payload
                .get("result_id")
                .and_then(Value::as_str)
                .and_then(|rid| dispatch.trace_object(rid).ok().flatten())
                .and_then(|obj| obj.data.get("result").cloned())
                .unwrap_or_else(|| json!({"state": state}));
            invocation.finish(result, state);
        } else {
            // Interrupted after durable admission: record Unknown, never silently replay.
            let unknown = json!({
                "ok": false,
                "error": {
                    "code": "outcome_unknown",
                    "message": format!("Runtime stopped after admitting {}. Invocation was not replayed.", spec.id),
                }
            });
            invocation.finish(unknown.clone(), InvocationState::Unknown.as_str());
            let (res_id, res_obj) = make_object("result", unknown)?;
            let _ = ctx.persist(&res_id, res_obj);
            let _ = ctx.record(
                ACTION_FINISHED,
                invocation_id,
                json!({
                    "action": spec.id.as_str(),
                    "invocation": invocation_id,
                    "state": "unknown",
                    "result_id": res_id,
                }),
                Some(format!("{ACTION_ADMITTED}:{invocation_id}")),
            );
        }
        self.insert_invocation(&ctx.session, spec.id.as_str(), Arc::clone(&invocation));
        Ok(Some(ActionOutcome::Async {
            invocation,
            state: InvocationState::Running,
            resource_path: Some(resource_path),
        }))
    }

    fn spawn_worker(
        self: &Arc<Self>,
        ctx: ActionContext,
        handler: Arc<dyn ActionHandler>,
        spec: ActionSpec,
        invocation: Arc<Invocation>,
        input: Value,
    ) {
        let worker_inv = Arc::clone(&invocation);
        let spawned = std::thread::Builder::new()
            .name("ansi-action".into())
            .spawn(move || {
                let cancel = worker_inv.cancellation();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handler.execute(&ctx, input, cancel.clone())
                }));
                let (result_value, state) = match outcome {
                    Ok(Ok(ActionExecutionResult::Succeeded(value))) => {
                        (value, InvocationState::Succeeded)
                    }
                    Ok(Ok(ActionExecutionResult::Failed(val))) => (val, InvocationState::Failed),
                    Ok(Ok(ActionExecutionResult::Cancelled(val))) => {
                        (val, InvocationState::Cancelled)
                    }
                    Ok(Err(error)) => {
                        let state = if cancel.load(Ordering::SeqCst) {
                            InvocationState::Cancelled
                        } else {
                            InvocationState::Failed
                        };
                        (
                            json!({"ok": false, "error": {"code": "execution_failed", "message": error.to_string()}}),
                            state,
                        )
                    }
                    Err(_panic) => (
                        json!({"ok": false, "error": {"code": "internal", "message": "action worker panicked"}}),
                        InvocationState::Failed,
                    ),
                };

                if let Ok((res_id, res_obj)) = make_object("result", result_value.clone()) {
                    let _ = ctx.persist(&res_id, res_obj);
                    let _ = ctx.record(
                        ACTION_FINISHED,
                        worker_inv.id(),
                        json!({
                            "action": spec.id.as_str(),
                            "invocation": worker_inv.id(),
                            "state": state.as_str(),
                            "result_id": res_id,
                        }),
                        Some(format!("{ACTION_ADMITTED}:{}", worker_inv.id())),
                    );
                }
                worker_inv.finish(result_value, state.as_str());
            });
        if let Err(error) = spawned {
            invocation.finish(
                json!({"ok": false, "error": {"code": "internal", "message": error.to_string()}}),
                InvocationState::Failed.as_str(),
            );
        }
    }
}

struct BrokeredAction {
    broker: Arc<ActionBroker>,
    ctx: ActionContext,
    handler: Arc<dyn ActionHandler>,
}

impl Action for BrokeredAction {
    fn spec(&self) -> ActionSpec {
        self.handler.spec()
    }

    fn invoke(&self, key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        self.broker.submit(&self.ctx, &self.handler, key, input)
    }

    fn invocation(&self, id: &str) -> Option<Arc<Invocation>> {
        self.broker
            .invocation(&self.ctx.session, self.handler.spec().id.as_str(), id)
    }

    fn invocations(&self) -> Vec<Arc<Invocation>> {
        self.broker
            .invocations(&self.ctx.session, self.handler.spec().id.as_str())
    }
}

impl ActionContext {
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
                .map_err(io::Error::other);
        }
        Dispatch::open(&self.database)
            .map_err(io::Error::other)?
            .persist_trace(&[(id, &object)], &[])
            .map_err(io::Error::other)
    }

    fn record(
        &self,
        kind: &str,
        id: &str,
        payload: Value,
        caused_by: Option<String>,
    ) -> io::Result<()> {
        let event_id = format!("{kind}:{id}");
        let draft = DraftEvent {
            event_type: kind.into(),
            source: "ansi:broker".into(),
            payload: payload
                .as_object()
                .cloned()
                .ok_or_else(|| io::Error::other("invalid action event payload"))?,
            idempotency_key: Some(event_id.clone()),
            caused_by,
            session_id: Some(self.session.clone()),
            run_id: Some(self.run.clone()),
            turn_id: None,
        };
        if let Some(sink) = &self.sink {
            sink.record(&event_id, &draft).map_err(io::Error::other)?;
            return Ok(());
        }
        let event = Event::from_draft(&event_id, jiff::Timestamp::now().as_millisecond(), draft);
        Dispatch::open(&self.database)
            .map_err(io::Error::other)?
            .append_trusted_event(event)
            .map_err(io::Error::other)?;
        Ok(())
    }
}

fn make_object(kind: &str, value: Value) -> io::Result<(String, Object)> {
    let mut data = Map::new();
    data.insert(kind.into(), value);
    let object = Object {
        kind: format!("action-{kind}"),
        schema: "ansi.action.v1".into(),
        data,
        links: Vec::new(),
    };
    Ok((
        object
            .content_address()
            .map_err(io::Error::other)?
            .to_string(),
        object,
    ))
}

#[cfg(test)]
mod tests;
