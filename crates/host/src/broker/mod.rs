//! Host action broker: schema validation, durable admission, idempotent
//! recovery, worker execution, and canonical journaling.
//!
//! Every external tool (`/tools/<group>/<name>` via `ansi-invoke` and
//! `/.actions/<group>/<name>` over 9P) executes through [`ActionBroker`].

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use ansi_dispatch::Dispatch;
use ansi_journal::{DraftEvent, Event};
use ansi_ninep::{
    ACTION_SPEC_VERSION, Action, ActionError, ActionErrorCode, ActionId, ActionOutcome, ActionSpec,
    CompiledSchema, Invocation, InvocationState,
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
    /// Retained async invocations scoped by `(session, action_id)`.
    invocations: Mutex<BTreeMap<ScopeKey, ScopeEntries>>,
}

#[derive(Default)]
struct ScopeEntries {
    by_id: BTreeMap<String, Arc<Invocation>>,
    order: VecDeque<String>,
}

impl Drop for ActionBroker {
    fn drop(&mut self) {
        let map = self
            .invocations
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        for scope in map.values() {
            for invocation in scope.by_id.values() {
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
            .and_then(|scope| scope.by_id.get(invocation_id))
            .cloned()
    }

    /// Lists retained invocations strictly within `(session, action_id)`.
    #[must_use]
    pub fn invocations(&self, session: &str, action_id: &str) -> Vec<Arc<Invocation>> {
        self.invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(session.to_owned(), action_id.to_owned()))
            .map(|scope| scope.by_id.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Evicts oldest terminal invocations to make room for a new one, returning
    /// `true` when space is available below [`MAX_RETAINED_INVOCATIONS`].
    fn ensure_capacity(&self, session: &str, action_id: &str) -> bool {
        let mut guard = self
            .invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(scope) = guard.get_mut(&(session.to_owned(), action_id.to_owned())) else {
            return true;
        };
        while scope.by_id.len() >= MAX_RETAINED_INVOCATIONS {
            let Some(pos) = scope
                .order
                .iter()
                .position(|id| scope.by_id.get(id).is_none_or(|inv| inv.is_terminal()))
            else {
                return false;
            };
            if let Some(evicted_id) = scope.order.remove(pos) {
                scope.by_id.remove(&evicted_id);
            }
        }
        true
    }

    fn insert_invocation(&self, session: &str, action_id: &str, invocation: Arc<Invocation>) {
        let mut guard = self
            .invocations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let scope = guard
            .entry((session.to_owned(), action_id.to_owned()))
            .or_default();
        let id = invocation.id().to_owned();
        if scope.by_id.insert(id.clone(), invocation).is_none() {
            scope.order.push_back(id);
        }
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
        let spec = build_spec(&id, permission.as_deref(), operation.as_ref());
        let validator = CompiledSchema::new(&spec.input_schema);
        Arc::new(BrokeredAction {
            broker: Arc::clone(self),
            spec,
            validator,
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
        let validator = CompiledSchema::new(&spec.input_schema);
        self.submit_with_spec(&spec, &validator, actor, ctx, operation, key, input)
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_with_spec(
        self: &Arc<Self>,
        spec: &ActionSpec,
        validator: &CompiledSchema,
        actor: Option<&str>,
        ctx: &Context,
        operation: &Arc<dyn Operation>,
        key: Option<&str>,
        input: Value,
    ) -> io::Result<ActionOutcome> {
        let admission_guard = self
            .admission_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if let Err(err) = validator.validate(&input) {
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

        if let Some(recovered) = self.try_recover(ctx, spec, &invocation_id, &input_id)? {
            return Ok(recovered);
        }

        if !self.ensure_capacity(&ctx.session, spec.id.as_str()) {
            return Ok(ActionOutcome::Refused(ActionError::new(
                ActionErrorCode::Internal,
                "this session has reached its retained invocation limit",
            )));
        }

        let invocation = Arc::new(
            Invocation::new(invocation_id.clone(), input.clone()).with_input_id(input_id.clone()),
        );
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
            spec.id.clone(),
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
            let stored_input_id = match existing.input_id() {
                Some(stored) => Some(stored.to_owned()),
                None => read_dispatch(ctx, |dispatch| {
                    Ok(dispatch
                        .get_event(&format!("{ACTION_ADMITTED}:{invocation_id}"))
                        .map_err(io::Error::other)?
                        .and_then(|event| {
                            event
                                .payload
                                .get("input_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        }))
                })?
                .flatten(),
            };
            if stored_input_id
                .as_deref()
                .is_some_and(|stored| stored != input_id)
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

        enum Recovered {
            Missing,
            Conflict,
            Finished {
                input: Value,
                state: String,
                result: Value,
            },
            Interrupted {
                input: Value,
            },
        }

        let Some(recovered) = read_dispatch(ctx, |dispatch| {
            let Some(admitted) = dispatch
                .get_event(&format!("{ACTION_ADMITTED}:{invocation_id}"))
                .map_err(io::Error::other)?
            else {
                return Ok(Recovered::Missing);
            };
            if admitted.payload.get("input_id").and_then(Value::as_str) != Some(input_id) {
                return Ok(Recovered::Conflict);
            }
            let recovered_input = dispatch
                .trace_object(input_id)
                .ok()
                .flatten()
                .and_then(|obj| obj.data.get("input").cloned())
                .unwrap_or(Value::Null);
            if let Some(finished) = dispatch
                .get_event(&format!("{ACTION_FINISHED}:{invocation_id}"))
                .map_err(io::Error::other)?
            {
                let state = finished
                    .payload
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                let result = finished
                    .payload
                    .get("result_id")
                    .and_then(Value::as_str)
                    .and_then(|rid| dispatch.trace_object(rid).ok().flatten())
                    .and_then(|obj| obj.data.get("result").cloned())
                    .unwrap_or_else(|| json!({"state": state}));
                Ok(Recovered::Finished {
                    input: recovered_input,
                    state,
                    result,
                })
            } else {
                Ok(Recovered::Interrupted {
                    input: recovered_input,
                })
            }
        })?
        else {
            return Ok(None);
        };

        let invocation = match recovered {
            Recovered::Missing => return Ok(None),
            Recovered::Conflict => {
                return Ok(Some(ActionOutcome::Refused(ActionError::new(
                    ActionErrorCode::KeyConflict,
                    "idempotency key already names a different input",
                ))));
            }
            Recovered::Finished {
                input,
                state,
                result,
            } => {
                let invocation = Arc::new(
                    Invocation::new(invocation_id.to_owned(), input).with_input_id(input_id),
                );
                invocation.finish(result, &state);
                invocation
            }
            Recovered::Interrupted { input } => {
                let invocation = Arc::new(
                    Invocation::new(invocation_id.to_owned(), input).with_input_id(input_id),
                );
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
                invocation
            }
        };
        self.insert_invocation(&ctx.session, spec.id.as_str(), Arc::clone(&invocation));
        Ok(Some(ActionOutcome::Admitted {
            invocation,
            resource_path: Some(resource_path),
        }))
    }
}

fn read_dispatch<T>(
    ctx: &Context,
    read: impl FnOnce(&Dispatch) -> io::Result<T>,
) -> io::Result<Option<T>> {
    if let Some(readers) = &ctx.readers {
        return readers.read(read).map(Some);
    }
    let dispatch = match Dispatch::open_read_only(&ctx.database) {
        Ok(dispatch) => dispatch,
        Err(_) if !ctx.database.exists() => return Ok(None),
        Err(error) => return Err(io::Error::other(error)),
    };
    read(&dispatch).map(Some)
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
    let ctx = ctx.for_invocation();
    let spawned = std::thread::Builder::new()
        .name("ansi-action".into())
        .spawn(move || {
            let cancel = worker_inv.cancellation();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                operation.execute_for(&ctx, input, cancel.clone())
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
        let mut finished = json!({
            "action": action_id,
            "invocation": invocation.id(),
            "state": state.as_str(),
            "result_id": res_id,
        });
        // A guarded call says which policy decided it, and how.
        if let Some(decision) = ctx.take_decision() {
            finished["policy"] = decision;
        }
        let _ = record_event(
            ctx,
            ACTION_FINISHED,
            invocation.id(),
            finished,
            Some(format!("{ACTION_ADMITTED}:{}", invocation.id())),
        );
    }
    invocation.finish(result_value, state.as_str());
    Ok(())
}

struct BrokeredAction {
    broker: Arc<ActionBroker>,
    spec: ActionSpec,
    validator: CompiledSchema,
    actor: Option<String>,
    ctx: Context,
    operation: Arc<dyn Operation>,
}

impl Action for BrokeredAction {
    fn spec(&self) -> ActionSpec {
        self.spec.clone()
    }

    fn invoke(&self, key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        self.broker.submit_with_spec(
            &self.spec,
            &self.validator,
            self.actor.as_deref(),
            &self.ctx,
            &self.operation,
            key,
            input,
        )
    }

    fn invocation(&self, id: &str) -> Option<Arc<Invocation>> {
        self.broker
            .invocation(&self.ctx.session, self.spec.id.as_str(), id)
    }

    fn invocations(&self) -> Vec<Arc<Invocation>> {
        self.broker
            .invocations(&self.ctx.session, self.spec.id.as_str())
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
