//! Host action broker: schema validation, durable admission, idempotent
//! recovery, worker execution, and canonical journaling.
//!
//! Every external tool (`/tools/<group>/<name>` via `ansi-invoke` and
//! `/.actions/<group>/<name>` over 9P) executes through [`ActionBroker`].

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use ansi_dispatch::Dispatch;
use ansi_journal::{DraftEvent, Event};
use ansi_ninep::{
    ACTION_SPEC_VERSION, Action, ActionError, ActionErrorCode, ActionId, ActionOutcome, ActionSpec,
    Invocation, InvocationState, validate_input,
};
use ansi_substrate::Object;
use serde_json::{Map, Value, json};

use crate::namespace::services::{Context, Operation, Outcome, failure};

/// Journal event emitted when an action is durably admitted.
pub const ACTION_ADMITTED: &str = "ansi.action.admitted";
/// Journal event emitted when an admitted action reaches a terminal state.
pub const ACTION_FINISHED: &str = "ansi.action.finished";

/// Maximum retained invocations per `(session, action_id)`.
const MAX_RETAINED_INVOCATIONS: usize = 128;

/// Key scoping retained invocations strictly to one `(session, action_id)`.
type ScopeKey = (String, String);

/// Centralized validation, durable admission, recovery, and journaling broker
/// for all external tools mounted in a namespace.
#[derive(Default)]
pub struct ActionBroker {
    /// Serializes durable admission and idempotency checks; never held during
    /// external execution.
    admission_lock: Mutex<()>,
    /// Retained async invocations scoped by `(session, action_id) -> (invocation_id -> Invocation)`.
    invocations: Mutex<BTreeMap<ScopeKey, BTreeMap<String, Arc<Invocation>>>>,
}

impl Drop for ActionBroker {
    fn drop(&mut self) {
        let map = self
            .invocations
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        for scope in map.values() {
            for invocation in scope.values() {
                invocation.request_cancel();
            }
        }
    }
}

impl ActionBroker {
    /// Creates an empty action broker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks up one retained invocation strictly within `(session, action_id)`.
    #[must_use]
    pub fn invocation(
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
    pub fn invocations(&self, session: &str, action_id: &str) -> Vec<Arc<Invocation>> {
        self.invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(session.to_owned(), action_id.to_owned()))
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default()
    }

    fn scope_len(&self, session: &str, action_id: &str) -> usize {
        self.invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(session.to_owned(), action_id.to_owned()))
            .map_or(0, BTreeMap::len)
    }

    fn insert_invocation(&self, session: &str, action_id: &str, invocation: Arc<Invocation>) {
        self.invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((session.to_owned(), action_id.to_owned()))
            .or_default()
            .insert(invocation.id().to_owned(), invocation);
    }

    /// Wraps `operation` as an [`ansi_ninep::Action`] bound to `ctx`.
    #[must_use]
    pub fn wrap_operation(
        self: &Arc<Self>,
        id: ActionId,
        permission: Option<String>,
        actor: Option<String>,
        ctx: Context,
        operation: Arc<dyn Operation>,
    ) -> Arc<dyn Action> {
        Arc::new(BrokeredAction {
            broker: Arc::clone(self),
            id,
            permission,
            actor,
            ctx,
            operation,
        })
    }

    /// Validates input, records durable admission, and spawns worker execution.
    ///
    /// # Errors
    ///
    /// Returns an I/O error only on fatal journal or thread-spawn failure.
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        self: &Arc<Self>,
        id: &ActionId,
        permission: Option<&str>,
        actor: Option<&str>,
        ctx: &Context,
        operation: &Arc<dyn Operation>,
        key: Option<&str>,
        input: Value,
    ) -> io::Result<ActionOutcome> {
        let spec = build_spec(id, permission, operation.as_ref());

        let admission_guard = self
            .admission_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if let Err(err) = validate_input(&spec.input_schema, &input) {
            return Ok(ActionOutcome::Refused(err));
        }
        if let Err(err) = operation.validate(&input) {
            return Ok(ActionOutcome::Refused(ActionError::validation(
                err.to_string(),
                None,
            )));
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

        if let Some(recovered) = self.try_recover(ctx, &spec, &invocation_id, &input_id)? {
            return Ok(recovered);
        }

        if self.scope_len(&ctx.session, spec.id.as_str()) >= MAX_RETAINED_INVOCATIONS {
            return Ok(ActionOutcome::Refused(ActionError::new(
                ActionErrorCode::Internal,
                "this session has reached its retained invocation limit",
            )));
        }

        let invocation = Arc::new(Invocation::new(invocation_id.clone(), input.clone()));
        let resource_path = format!("{}/{invocation_id}", spec.id.protocol_path());
        persist_object(ctx, &input_id, input_object)?;
        record_event(
            ctx,
            ACTION_ADMITTED,
            &invocation_id,
            json!({
                "action": spec.id.as_str(),
                "actor": actor,
                "invocation": invocation_id,
                "key": key_str,
                "input_id": input_id,
                "resource_path": resource_path,
            }),
            None,
        )?;
        self.insert_invocation(&ctx.session, spec.id.as_str(), Arc::clone(&invocation));
        drop(admission_guard);

        spawn_worker(
            ctx.clone(),
            Arc::clone(operation),
            spec.id,
            Arc::clone(&invocation),
            input,
        );
        Ok(ActionOutcome::Admitted {
            invocation,
            resource_path: Some(resource_path),
        })
    }

    fn try_recover(
        &self,
        ctx: &Context,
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
                ))));
            }
            return Ok(Some(ActionOutcome::Admitted {
                invocation: existing,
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
            let unknown = failure(
                "outcome_unknown",
                &format!(
                    "Runtime stopped after admitting {}. Invocation was not replayed.",
                    spec.id
                ),
            );
            let _ = finish_invocation(
                ctx,
                spec.id.as_str(),
                &invocation,
                unknown,
                InvocationState::Unknown,
            );
        }
        self.insert_invocation(&ctx.session, spec.id.as_str(), Arc::clone(&invocation));
        Ok(Some(ActionOutcome::Admitted {
            invocation,
            resource_path: Some(resource_path),
        }))
    }
}

fn build_spec(id: &ActionId, permission: Option<&str>, operation: &dyn Operation) -> ActionSpec {
    let help = operation.help();
    let description = help
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(id.as_str())
        .trim()
        .to_owned();
    ActionSpec {
        schema_version: ACTION_SPEC_VERSION,
        id: id.clone(),
        description,
        input_schema: operation.schema(),
        command_path: None,
        permission: permission.map(str::to_owned),
        synchronous: false,
    }
}

fn spawn_worker(
    ctx: Context,
    operation: Arc<dyn Operation>,
    id: ActionId,
    invocation: Arc<Invocation>,
    input: Value,
) {
    let worker_inv = Arc::clone(&invocation);
    let spawned = std::thread::Builder::new()
        .name("ansi-action".into())
        .spawn(move || {
            let cancel = worker_inv.cancellation();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                operation.execute(input, cancel.clone())
            }));
            let (result_value, state) = match outcome {
                Ok(Ok(Outcome::Succeeded(value))) => (value, InvocationState::Succeeded),
                Ok(Ok(Outcome::Failed(val))) => (val, InvocationState::Failed),
                Ok(Ok(Outcome::Cancelled(val))) => (val, InvocationState::Cancelled),
                Ok(Err(error)) => {
                    let state = if cancel.load(Ordering::SeqCst) {
                        InvocationState::Cancelled
                    } else {
                        InvocationState::Failed
                    };
                    (failure("execution_failed", &error.to_string()), state)
                }
                Err(_panic) => (
                    failure("internal", "action worker panicked"),
                    InvocationState::Failed,
                ),
            };
            let _ = finish_invocation(&ctx, id.as_str(), &worker_inv, result_value, state);
        });
    if let Err(error) = spawned {
        invocation.finish(
            failure("internal", &error.to_string()),
            InvocationState::Failed.as_str(),
        );
    }
}

fn finish_invocation(
    ctx: &Context,
    action_id: &str,
    invocation: &Invocation,
    result_value: Value,
    state: InvocationState,
) -> io::Result<()> {
    if let Ok((res_id, res_obj)) = make_object("result", result_value.clone()) {
        let _ = persist_object(ctx, &res_id, res_obj);
        let _ = record_event(
            ctx,
            ACTION_FINISHED,
            invocation.id(),
            json!({
                "action": action_id,
                "invocation": invocation.id(),
                "state": state.as_str(),
                "result_id": res_id,
            }),
            Some(format!("{ACTION_ADMITTED}:{}", invocation.id())),
        );
    }
    invocation.finish(result_value, state.as_str());
    Ok(())
}

struct BrokeredAction {
    broker: Arc<ActionBroker>,
    id: ActionId,
    permission: Option<String>,
    actor: Option<String>,
    ctx: Context,
    operation: Arc<dyn Operation>,
}

impl Action for BrokeredAction {
    fn spec(&self) -> ActionSpec {
        build_spec(
            &self.id,
            self.permission.as_deref(),
            self.operation.as_ref(),
        )
    }

    fn invoke(&self, key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        self.broker.submit(
            &self.id,
            self.permission.as_deref(),
            self.actor.as_deref(),
            &self.ctx,
            &self.operation,
            key,
            input,
        )
    }

    fn invocation(&self, id: &str) -> Option<Arc<Invocation>> {
        self.broker
            .invocation(&self.ctx.session, self.id.as_str(), id)
    }

    fn invocations(&self) -> Vec<Arc<Invocation>> {
        self.broker.invocations(&self.ctx.session, self.id.as_str())
    }
}

pub(crate) fn persist_object(ctx: &Context, id: &str, object: Object) -> io::Result<()> {
    if let Some(sink) = &ctx.sink {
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
    Dispatch::open(&ctx.database)
        .map_err(io::Error::other)?
        .persist_trace(&[(id, &object)], &[])
        .map_err(io::Error::other)
}

pub(crate) fn record_event(
    ctx: &Context,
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
        session_id: Some(ctx.session.clone()),
        run_id: Some(ctx.run.clone()),
        turn_id: None,
    };
    if let Some(sink) = &ctx.sink {
        sink.record(&event_id, &draft).map_err(io::Error::other)?;
        return Ok(());
    }
    let event = Event::from_draft(&event_id, jiff::Timestamp::now().as_millisecond(), draft);
    Dispatch::open(&ctx.database)
        .map_err(io::Error::other)?
        .append_trusted_event(event)
        .map_err(io::Error::other)?;
    Ok(())
}

pub(crate) fn make_object(kind: &str, value: Value) -> io::Result<(String, Object)> {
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
