//! Handles child lifecycle operations within the runtime actor.

use super::{
    ActorState, BTreeMap, BTreeSet, Dispatch, DraftEvent, Event, EventFilter, InvocationContext,
    Map, Path, QueueItemId, RuntimeError, Uuid, Value, current_time_ms, format_timestamp,
    next_event_id, runtime_identity,
};

use crate::session_request::{Admission, Message, SessionEnvelope, SessionRequest};

mod admit;
use admit::*;
mod cancel;
pub(super) use cancel::cancel_turn_tree;
use cancel::*;
mod facts;
use facts::*;
mod recover;
pub(super) use recover::{recover_interrupted_children, recover_open_calls};
mod results;
use results::*;
pub(super) use results::{append_child_fact, record_child_results};

/// Which lookup a selector takes: a cancel may name any session by its name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lookup {
    Cancel,
    Other,
}

/// A field the request carries only in some cases, which this case needs.
fn required<'a>(value: Option<&'a str>, name: &str) -> Result<&'a str, RuntimeError> {
    value
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RuntimeError::new(format!("job request requires {name}")))
}

fn resolve_session_id(
    dispatch: &Dispatch,
    lookup: Lookup,
    selector: &str,
) -> Result<String, RuntimeError> {
    let mut ids = BTreeSet::new();
    for session in dispatch.list_sessions()? {
        ids.insert(session.session_id().as_str().to_owned());
    }
    let mut names = BTreeMap::new();
    if lookup == Lookup::Cancel {
        let projection = crate::Projection::new(dispatch);
        names = projection.session_names()?;
        for id in projection.first_turns()?.keys() {
            ids.insert(id.clone());
        }
    }
    let candidates = ids
        .iter()
        .map(|id| (id.as_str(), names.get(id).map(String::as_str)));
    match crate::select_session(candidates, selector) {
        crate::Selection::Unique(id) => Ok(id),
        crate::Selection::Ambiguous => Err(RuntimeError::new(format!(
            "ambiguous session ID {selector:?}; use a longer prefix"
        ))),
        crate::Selection::None => Err(RuntimeError::new(format!(
            "unknown session ID {selector:?}"
        ))),
    }
}

/// Whether a request only reads, so the reader pool may answer it: see
/// [`SessionRequest::is_read`]. A request that does not parse is not a read,
/// and the actor refuses it.
pub(super) fn is_read_action(params: &Map<String, Value>) -> bool {
    SessionEnvelope::parse(params.clone()).is_ok_and(|envelope| envelope.request.is_read())
}

/// Answers a read-only request from the journal.
///
/// The actor and the server's reader pool both call this, so a read sees
/// the same thing whichever path it took.
pub(super) fn session_read(
    dispatch: &Dispatch,
    children: &[crate::runtime_services::Delegation],
    request: &SessionRequest,
) -> Result<Value, RuntimeError> {
    match request {
        SessionRequest::List => {
            let mut result = Vec::new();
            for session in dispatch.list_sessions()? {
                let id = session.session_id().as_str();
                result.push(crate::runtime_services::session_status(
                    dispatch,
                    id,
                    children.iter().find(|child| child.session_id == id),
                )?);
            }
            Ok(serde_json::json!({ "sessions": result }))
        }
        SessionRequest::Show { id } => {
            let id = resolve_session_id(dispatch, Lookup::Other, id)?;
            let delegation = children.iter().find(|child| child.session_id == id);
            crate::runtime_services::session_status(dispatch, &id, delegation)
                .map_err(RuntimeError::from)
        }
        _write => Err(RuntimeError::new("this session action changes state")),
    }
}

pub(super) fn session_control(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    params: Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let SessionEnvelope {
        origin,
        caller_session,
        mut request,
    } = SessionEnvelope::parse(params).map_err(RuntimeError::new)?;
    let children = state.children(dispatch)?;
    if request.is_read() {
        return session_read(dispatch, &children, &request);
    }
    match &mut request {
        // A first turn names a session that does not exist until it is
        // queued, so its id is taken as given, never as a prefix or a name.
        SessionRequest::Send(message) if message.agent.is_some() => {
            message.id.parse::<ansi_dispatch::SessionId>()?;
        }
        SessionRequest::Send(Message { id, .. }) | SessionRequest::Show { id } => {
            *id = resolve_session_id(dispatch, Lookup::Other, id)?;
        }
        SessionRequest::Cancel { id, .. } => {
            *id = resolve_session_id(dispatch, Lookup::Cancel, id)?;
        }
        _unresolved => {}
    }
    let is_guest = origin.as_deref() == Some("guest");
    match request {
        SessionRequest::Admit(admission) => {
            if state.stopping.is_some() {
                return Err(RuntimeError::new("the runtime is stopping"));
            }
            if is_guest && caller_session.as_deref() != Some(admission.parent.as_str()) {
                return Err(RuntimeError::new(
                    "an agent can spawn children only under its own session",
                ));
            }
            // A request from the session's own namespace, written to
            // /sessions/new, is the session acting for itself; the socket
            // never accepts that origin.
            let origin = match origin.as_deref() {
                Some("namespace" | "guest") => AdmissionOrigin::Namespace,
                _other => AdmissionOrigin::Shell,
            };
            admit_child(dispatch, state, &admission, origin, &children)
        }
        SessionRequest::Cancel {
            id,
            run,
            reason,
            cascade,
        } => {
            let id = id.as_str();
            if is_guest {
                let target_delegation = children.iter().find(|child| child.session_id == id);
                let authorized = caller_session.as_deref() == Some(id)
                    || target_delegation.is_some_and(|d| {
                        caller_session.as_deref() == Some(d.parent_session.as_str())
                    });
                if !authorized {
                    return Err(RuntimeError::new(
                        "an agent can cancel only itself or its direct children",
                    ));
                }
            }
            // A cancel that names a run ends that run alone, as a frontend
            // cancels the turn it submitted; without one it ends the
            // session's active turns.
            if let Some(run) = run {
                let run_id = run.parse::<ansi_dispatch::RunId>()?;
                let reason = reason.as_deref().unwrap_or("explicit run cancellation");
                let now = current_time_ms()?;
                let outcome = dispatch.cancel_run(
                    &run_id,
                    Some(id),
                    Some(reason),
                    ansi_dispatch::CancellationIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                )?;
                if !matches!(
                    outcome.status(),
                    ansi_dispatch::CancellationStatus::AlreadyTerminal
                        | ansi_dispatch::CancellationStatus::Unknown
                ) && let Some(item) = outcome.queue_item_id()
                {
                    cancel_turn_tree(dispatch, state, item)?;
                }
                return crate::runtime_services::session_status(
                    dispatch,
                    id,
                    children.iter().find(|child| child.session_id == id),
                )
                .map_err(RuntimeError::from);
            }
            let sessions = BTreeSet::from([id.to_owned()]);
            let sessions = if cascade {
                cancel_child_turns(
                    dispatch,
                    &children,
                    sessions,
                    "explicit subtree cancellation",
                )?
            } else {
                cancel_child_turns(dispatch, &[], sessions, "explicit session cancellation")?
            };
            for active in state.active_agents.values() {
                if sessions.contains(&active.session) {
                    let _cancelled = active
                        .cancellation
                        .cancel(ansi_agent::AbortReason::Cancelled);
                }
            }
            crate::runtime_services::session_status(
                dispatch,
                id,
                children.iter().find(|child| child.session_id == id),
            )
            .map_err(RuntimeError::from)
        }
        request @ (SessionRequest::Show { .. } | SessionRequest::List) => {
            session_read(dispatch, &children, &request)
        }
        SessionRequest::Name { .. }
        | SessionRequest::Fork { .. }
        | SessionRequest::Bind { .. }
        | SessionRequest::Command { .. }
            if is_guest =>
        {
            Err(RuntimeError::new(
                "a fact about a session is stated by its frontend, not by an agent",
            ))
        }
        SessionRequest::Name { id, name } => name_session(dispatch, &id, name.as_deref()),
        SessionRequest::Fork { id, turn } => fork_session(dispatch, &id, turn),
        SessionRequest::Bind { id, workspace } => bind_shell(dispatch, &id, &workspace),
        SessionRequest::Command { id, record } => record_shell_command(dispatch, &id, &record),
        SessionRequest::Send(message) => {
            let Message {
                id,
                text,
                agent,
                revision_id,
                context,
                input,
                key,
            } = message;
            let id = id.as_str();
            let delegation = children.iter().find(|child| child.session_id == id);
            {
                if state.stopping.is_some() {
                    return Err(RuntimeError::new("the runtime is stopping"));
                }
                if is_guest
                    && !delegation.is_some_and(|d| {
                        caller_session.as_deref() == Some(d.parent_session.as_str())
                    })
                {
                    return Err(RuntimeError::new(
                        "an agent can send follow-ups only to its direct children",
                    ));
                }
                let turns = crate::Projection::new(dispatch).turns(id)?;
                // A retried submission must resolve before allocating a new run,
                // or applying admission limits to work already admitted.
                if let Some(key) = key.as_deref().filter(|key| !key.is_empty()) {
                    let retry_key = format!("job-send:{id}:{key}");
                    for (index, turn) in turns.iter().enumerate() {
                        let event = dispatch
                            .get_event(turn.event_id())?
                            .ok_or_else(|| RuntimeError::new("the session's request is missing"))?;
                        if event.idempotency_key.as_deref() != Some(retry_key.as_str()) {
                            continue;
                        }
                        if event.payload.get("message").and_then(Value::as_str)
                            != Some(text.as_str())
                            || input.as_ref()
                                != event.payload.get("input").and_then(Value::as_object)
                            || agent
                                .as_deref()
                                .is_some_and(|agent| agent != turn.target_agent())
                            || revision_id
                                .as_deref()
                                .is_some_and(|revision| Some(revision) != turn.project_revision())
                            || context.as_ref().is_some_and(|context| {
                                Some(context)
                                    != event.payload.get("context").and_then(Value::as_object)
                            })
                        {
                            return Err(RuntimeError::new(
                                "submission key already names a different request",
                            ));
                        }
                        let run_id = event.run_id.as_deref().ok_or_else(|| {
                            RuntimeError::new("the retained request has no run id")
                        })?;
                        let mut status =
                            crate::runtime_services::session_status(dispatch, id, delegation)?;
                        status["queued"] = serde_json::json!({
                            "turn": index + 1,
                            "event_id": turn.event_id(),
                            "queue_item_id": turn.id().as_str(),
                            "run_id": run_id,
                        });
                        return Ok(status);
                    }
                }
                if let Some(delegation) = delegation
                    && tree_outstanding(dispatch, &children, &delegation.root_session)?
                        >= delegation.limits.max_outstanding
                {
                    return Err(RuntimeError::new(
                        "the delegation tree reached its outstanding turn limit",
                    ));
                }
                // A follow-up inherits the session's agent, revision, and
                // context from its latest turn; a first turn names them, the
                // way session.start does, and a caller may pin a newer
                // revision or a fresh context on any turn.
                let turn_number = turns.len() + 1;
                let latest = turns
                    .last()
                    .map(|turn| -> Result<_, RuntimeError> {
                        let event = dispatch
                            .get_event(turn.event_id())?
                            .ok_or_else(|| RuntimeError::new("the session's request is missing"))?;
                        Ok((turn, event))
                    })
                    .transpose()?;
                let agent_slug = match &latest {
                    Some((turn, _event)) => turn.target_agent().to_owned(),
                    None => agent
                        .filter(|agent| !agent.is_empty())
                        .ok_or_else(|| RuntimeError::new("the session has no turns"))?,
                };
                let revision_id = match revision_id {
                    Some(revision_id) if !revision_id.is_empty() => revision_id,
                    None if latest.is_none() && !is_guest => {
                        state.project.revision.revision_id().to_owned()
                    }
                    _inherited => latest
                        .as_ref()
                        .and_then(|(turn, _event)| turn.project_revision())
                        .ok_or_else(|| RuntimeError::new("the session has no pinned revision"))?
                        .to_owned(),
                };
                let context = match context {
                    Some(context) => {
                        let value = Value::Object(context);
                        if let Some(InvocationContext::Delegated { .. }) =
                            InvocationContext::from_value(Some(&value))
                                .map_err(RuntimeError::new)?
                        {
                            return Err(RuntimeError::new("children require validated admission"));
                        }
                        match value {
                            Value::Object(context) => context,
                            _scalar => unreachable!("the context was an object"),
                        }
                    }
                    None => latest
                        .as_ref()
                        .and_then(|(_turn, event)| event.payload.get("context"))
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                };
                let revision = state
                    .project
                    .archive
                    .load(&revision_id)?
                    .ok_or_else(|| RuntimeError::new("the session's revision is missing"))?;
                let agent = revision
                    .agent(&agent_slug)
                    .ok_or_else(|| RuntimeError::new("the session's agent is missing"))?;
                validate_turn_input(agent, input.as_ref(), latest.is_none())?;
                let context = if latest.is_none() && context.is_empty() && !is_guest {
                    let invocation = InvocationContext::Standalone {
                        cwd: super::agent_base_directory(agent, revision.project_root()),
                    };
                    serde_json::to_value(invocation)?
                        .as_object()
                        .cloned()
                        .ok_or_else(|| RuntimeError::new("invalid standalone invocation context"))?
                } else {
                    context
                };
                let run_id = format!("run-{}", Uuid::new_v4());
                let request = ansi_dispatch::SessionMessageRequest::new(
                    &text,
                    &agent_slug,
                    id.parse::<ansi_dispatch::SessionId>()?,
                    revision_id,
                    run_id.parse::<ansi_dispatch::RunId>()?,
                )
                .with_context(context)
                .with_input(input)
                .with_lock_keys(agent.locks.clone());
                let request = match key {
                    Some(key) if !key.is_empty() => {
                        request.with_idempotency_key(format!("job-send:{id}:{key}"))
                    }
                    _unkeyed => request,
                };
                let now = current_time_ms()?;
                let queued = dispatch.submit_session_message(
                    &request,
                    ansi_dispatch::SessionMessageIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                )?;
                let run_id = queued.run_id().as_str();
                let mut status = crate::runtime_services::session_status(dispatch, id, delegation)?;
                status["queued"] = serde_json::json!({
                    "turn": turn_number,
                    "event_id": queued.event_id(),
                    "queue_item_id": queued.queue_item_id().as_str(),
                    "run_id": run_id,
                });
                Ok(status)
            }
        }
    }
}

/// Inputs are data, never execution context. The first direct invocation
/// must satisfy its pinned declaration; text-only follow-ups remain valid.
fn validate_turn_input(
    agent: &ansi_manifest::AgentSpec,
    input: Option<&Map<String, Value>>,
    first: bool,
) -> Result<(), RuntimeError> {
    let Some(contract) = &agent.input else {
        return Ok(());
    };
    if !first && input.is_none() {
        return Ok(());
    }
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&Value::Object(contract.schema.clone()))
        .map_err(|error| RuntimeError::new(format!("invalid agent input schema: {error}")))?;
    let value = Value::Object(input.cloned().unwrap_or_default());
    validator
        .validate(&value)
        .map_err(|error| RuntimeError::new(format!("invalid agent input: {error}")))
}
