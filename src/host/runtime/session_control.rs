//! Handles child lifecycle operations within the runtime actor.

use super::{
    ActorState, BTreeMap, BTreeSet, Dispatch, DraftEvent, Event, EventFilter, ExecutorLease,
    ExecutorView, InvocationContext, Map, Path, PathBuf, QueueItemId, QueueLane, RuntimeError,
    Uuid, Value, current_time_ms, executor_views, format_timestamp, next_event_id,
    runtime_identity, terminate_shell_session,
};

#[cfg(test)]
use super::{Arc, CancellationToken};
use crate::host::session_request::{Admission, Message, SessionEnvelope, SessionRequest};

mod executors;
#[cfg(test)]
pub(super) use executors::open_executor;
use executors::*;
mod questions;
use questions::*;
mod recover;
use recover::*;
pub(super) use recover::{recover_interrupted_children, recover_open_calls};
mod admit;
use admit::*;
mod cancel;
pub(super) use cancel::cancel_turn_tree;
use cancel::*;
mod results;
use results::*;
mod facts;
use facts::*;
pub(super) use results::{append_child_fact, record_child_results};

/// Which lookup a selector takes: an answer may name a session that only
/// has questions, and a cancel may name any session by its name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lookup {
    Answer,
    Cancel,
    Other,
}

/// A parent starts or stops waiting on child `id`; the reply says whether it
/// is waiting and whether its run is ready to go on.
fn wait_on_child(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    lease: Option<ExecutorLease>,
    id: &str,
    waiting: bool,
) -> Result<Value, RuntimeError> {
    let lease = lease.ok_or_else(|| RuntimeError::new("an executor lease is required"))?;
    let waiting = set_executor_waiting(dispatch, state, &lease.token, id, waiting)?;
    let ready = waiting
        || !lease
            .source_active
            .load(std::sync::atomic::Ordering::SeqCst)
        || resume_child_run(dispatch, state, &lease.run)?;
    Ok(serde_json::json!({"waiting": waiting, "ready": ready}))
}

/// A field the request carries only in some cases, which this case needs.
fn required<'a>(value: Option<&'a str>, name: &str) -> Result<&'a str, RuntimeError> {
    value
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RuntimeError::new(format!("job request requires {name}")))
}

fn resolve_session_id(
    dispatch: &Dispatch,
    children: &[crate::host::runtime_services::Delegation],
    lookup: Lookup,
    selector: &str,
) -> Result<String, RuntimeError> {
    if lookup == Lookup::Answer
        && !crate::host::runtime_services::child_questions(dispatch, selector)?.is_empty()
    {
        return Ok(selector.to_owned());
    }
    let mut ids = BTreeSet::new();
    for session in dispatch.list_sessions()? {
        ids.insert(session.session_id().as_str().to_owned());
    }
    for setup in crate::host::runtime_services::incomplete_delegations(dispatch, children)? {
        if let Some(id) = setup.get("id").and_then(Value::as_str) {
            ids.insert(id.to_owned());
        }
    }
    let mut names = BTreeMap::new();
    if lookup == Lookup::Cancel {
        let projection = crate::host::Projection::new(dispatch);
        names = projection.session_names()?;
        for id in projection.first_turns()?.keys() {
            ids.insert(id.clone());
        }
    }
    let candidates = ids
        .iter()
        .map(|id| (id.as_str(), names.get(id).map(String::as_str)));
    match crate::host::select_session(candidates, selector) {
        crate::host::Selection::Unique(id) => Ok(id),
        crate::host::Selection::Ambiguous => Err(RuntimeError::new(format!(
            "ambiguous session ID {selector:?}; use a longer prefix"
        ))),
        crate::host::Selection::None => Err(RuntimeError::new(format!(
            "unknown session ID {selector:?}"
        ))),
    }
}

/// Whether a request only reads, so the reader pool may answer it: see
/// [`SessionRequest::is_read`]. A request that does not parse is not a read,
/// and the actor refuses it.
pub(super) fn is_read_action(params: &Map<String, Value>) -> bool {
    SessionEnvelope::parse(params.clone())
        .is_ok_and(|envelope| envelope.request.is_read(envelope.lease.as_deref()))
}

/// Answers a read-only request from the journal and the executor view.
///
/// The actor and the server's reader pool both call this, so a read sees
/// the same thing whichever path it took.
pub(super) fn session_read(
    dispatch: &Dispatch,
    children: &[crate::host::runtime_services::Delegation],
    executors: &BTreeMap<String, ExecutorView>,
    lease: Option<&str>,
    request: &SessionRequest,
) -> Result<Value, RuntimeError> {
    // The selector is judged before the lease, as the actor judges it, so an
    // ambiguous or unknown id is what a caller with a stale lease hears.
    let shown = match request {
        SessionRequest::Show { id } => {
            Some(resolve_session_id(dispatch, children, Lookup::Other, id)?)
        }
        _other => None,
    };
    if let Some(token) = lease {
        let lease = executors
            .get(token)
            .ok_or_else(|| RuntimeError::new("the executor lease is not active"))?;
        if lease.cancelled {
            return Err(RuntimeError::new("the executor lease was cancelled"));
        }
    }
    match request {
        SessionRequest::List => {
            let mut result = Vec::new();
            for session in dispatch.list_sessions()? {
                let id = session.session_id().as_str();
                result.push(crate::host::runtime_services::session_status(
                    dispatch,
                    id,
                    children.iter().find(|child| child.session_id == id),
                )?);
            }
            Ok(serde_json::json!({
                "sessions": result,
                "setups": crate::host::runtime_services::incomplete_delegations(dispatch, children)?,
            }))
        }
        SessionRequest::Show { .. } => {
            let id = shown.expect("a show resolved its selector above");
            let delegation = children.iter().find(|child| child.session_id == id);
            if delegation.is_none() {
                for setup in
                    crate::host::runtime_services::incomplete_delegations(dispatch, children)?
                {
                    if setup["id"] == id {
                        return Ok(setup);
                    }
                }
            }
            crate::host::runtime_services::session_status(dispatch, &id, delegation)
                .map_err(RuntimeError::from)
        }
        SessionRequest::Questions { id } => question_view(dispatch, id, true, None),
        SessionRequest::QuestionShow { id, question_id } => question_view(
            dispatch,
            required(id.as_deref(), "id")?,
            false,
            question_id.as_deref(),
        ),
        _write => Err(RuntimeError::new("this session action changes state")),
    }
}

pub(super) fn session_control(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    params: Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let SessionEnvelope {
        lease: token,
        origin,
        mut request,
    } = SessionEnvelope::parse(params).map_err(RuntimeError::new)?;
    let children = state.children(dispatch)?;
    if request.is_read(token.as_deref()) {
        return session_read(
            dispatch,
            &children,
            &executor_views(state),
            token.as_deref(),
            &request,
        );
    }
    match &mut request {
        // A first turn names a session that does not exist until it is
        // queued, so its id is taken as given, never as a prefix or a name.
        SessionRequest::Send(message) if message.agent.is_some() => {
            message.id.parse::<ansi_dispatch::SessionId>()?;
        }
        SessionRequest::Send(Message { id, .. }) | SessionRequest::Show { id } => {
            *id = resolve_session_id(dispatch, &children, Lookup::Other, id)?;
        }
        SessionRequest::Cancel { id, .. } => {
            *id = resolve_session_id(dispatch, &children, Lookup::Cancel, id)?;
        }
        SessionRequest::Answer { id, .. } => {
            *id = resolve_session_id(dispatch, &children, Lookup::Answer, id)?;
        }
        _unresolved => {}
    }
    let lease = authorize_executor(dispatch, state, token.as_deref(), &mut request)?;
    match request {
        SessionRequest::HistoryNotice { id: session, path } => {
            if lease.is_some()
                || !crate::host::Projection::new(dispatch)
                    .shell_bindings()?
                    .contains_key(&session)
            {
                return Err(RuntimeError::new(
                    "history notices belong to registered human shells",
                ));
            }
            if !Path::new(&path).is_absolute() {
                return Err(RuntimeError::new("a history notice path must be absolute"));
            }
            append_child_fact(
                dispatch,
                "history_notice",
                &session,
                &session,
                serde_json::json!({"path": path}),
                Some(format!("history-notice:{session}:{path}")),
            )?;
            Ok(serde_json::json!({"registered": true}))
        }
        request @ (SessionRequest::Ask { .. }
        | SessionRequest::QuestionShow { .. }
        | SessionRequest::ClaimInput { .. }
        | SessionRequest::Answer { .. }) => {
            question_request(&request, dispatch, state, lease.as_ref())
        }
        SessionRequest::ExecutionRequests
        | SessionRequest::ExecutionAccepted
        | SessionRequest::ExecutionStarted
        | SessionRequest::ExecutionResult
        | SessionRequest::ExecutionCancel => Err(RuntimeError::new(
            "host command staging has been removed; commands execute in the runtime",
        )),
        SessionRequest::ExecutorClose => {
            let token = required(token.as_deref(), "lease")?;
            if let Some(lease) = state.executors.remove(token) {
                append_child_fact(
                    dispatch,
                    "executor_closed",
                    &lease.session,
                    &lease.session,
                    serde_json::json!({"run": lease.run, "executor": token}),
                    Some(format!("executor-closed:{token}")),
                )?;
                for question in
                    crate::host::runtime_services::child_questions(dispatch, &lease.session)?
                {
                    if question["run"] == lease.run
                        && question["answer"].is_null()
                        && question["closed"] != true
                    {
                        append_child_fact(
                            dispatch,
                            "question_closed",
                            &lease.session,
                            &lease.session,
                            serde_json::json!({"run": lease.run, "question_id": question["question_id"]}),
                            None,
                        )?;
                    }
                }
            }
            Ok(Value::Null)
        }
        SessionRequest::ExecutorStarted { pid } => {
            let lease = lease.ok_or_else(|| RuntimeError::new("an executor lease is required"))?;
            let pid = pid.ok_or_else(|| RuntimeError::new("the executor has no process"))?;
            let stamp = process_stamp(pid)
                .ok_or_else(|| RuntimeError::new("the executor process exited before admission"))?;
            append_child_fact(
                dispatch,
                "executor_started",
                &lease.session,
                &lease.session,
                serde_json::json!({"run": lease.run, "executor": lease.token, "pid": pid, "started": stamp}),
                Some(format!("executor-started:{}", lease.token)),
            )?;
            Ok(Value::Null)
        }
        SessionRequest::SourceDone => {
            let lease = lease.ok_or_else(|| RuntimeError::new("an executor lease is required"))?;
            lease
                .source_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(Value::Null)
        }
        SessionRequest::Resume { run } => Ok(Value::Bool(resume_child_run(dispatch, state, &run)?)),
        SessionRequest::WaitOn { id } => wait_on_child(dispatch, state, lease, &id, true),
        SessionRequest::WaitOff { id } => wait_on_child(dispatch, state, lease, &id, false),
        SessionRequest::Admit(admission) => {
            if state.stopping.is_some() {
                return Err(RuntimeError::new("the runtime is stopping"));
            }
            // A request from the session's own namespace, written to
            // /agents/new, is the session acting for itself; the socket
            // never accepts that origin.
            let origin = match (&lease, origin.as_deref()) {
                (Some(lease), _origin) => AdmissionOrigin::Lease(lease),
                (None, Some("namespace")) => AdmissionOrigin::Namespace,
                (None, _other) => AdmissionOrigin::Shell,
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
            if let Some(lease) = &lease
                && id != lease.session
                && !children
                    .iter()
                    .any(|child| child.session_id == id && child.parent_session == lease.session)
            {
                return Err(RuntimeError::new(
                    "an agent can cancel only itself or its direct children",
                ));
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
                if let Some(item) = outcome.queue_item_id() {
                    cancel_turn_tree(dispatch, state, item)?;
                }
                return crate::host::runtime_services::session_status(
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
            for lease in state.executors.values() {
                if sessions.contains(&lease.session) {
                    let _cancelled = lease
                        .cancellation
                        .cancel(ansi_agent::AbortReason::Cancelled);
                }
            }
            crate::host::runtime_services::session_status(
                dispatch,
                id,
                children.iter().find(|child| child.session_id == id),
            )
            .map_err(RuntimeError::from)
        }
        request @ (SessionRequest::Show { .. }
        | SessionRequest::List
        | SessionRequest::Questions { .. }) => session_read(
            dispatch,
            &children,
            &executor_views(state),
            token.as_deref(),
            &request,
        ),
        SessionRequest::Name { .. }
        | SessionRequest::Fork { .. }
        | SessionRequest::Bind { .. }
        | SessionRequest::Command { .. }
            if lease.is_some() =>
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
                key,
            } = message;
            let id = id.as_str();
            let delegation = children.iter().find(|child| child.session_id == id);
            {
                if state.stopping.is_some() {
                    return Err(RuntimeError::new("the runtime is stopping"));
                }
                if let Some(lease) = &lease
                    && delegation
                        .is_none_or(|delegation| delegation.parent_session != lease.session)
                {
                    return Err(RuntimeError::new(
                        "an agent can send follow-ups only to its direct children",
                    ));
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
                let turns = crate::host::Projection::new(dispatch).turns(id)?;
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
                let run_id = format!("run-{}", Uuid::new_v4());
                let request = ansi_dispatch::SessionMessageRequest::new(
                    &text,
                    &agent_slug,
                    id.parse::<ansi_dispatch::SessionId>()?,
                    &revision_id,
                    run_id.parse::<ansi_dispatch::RunId>()?,
                )
                .with_context(context)
                .with_lock_keys(agent.locks.clone())
                .with_idempotency_key(format!(
                    "job-send:{id}:{}",
                    key.unwrap_or_else(|| Uuid::new_v4().to_string())
                ));
                let now = current_time_ms()?;
                let submitted = dispatch.submit_session_message(
                    &request,
                    ansi_dispatch::SessionMessageIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                )?;
                let mut status =
                    crate::host::runtime_services::session_status(dispatch, id, delegation)?;
                status["queued"] = serde_json::json!({
                    "turn": turn_number,
                    "event_id": submitted.event_id(),
                    "queue_item_id": submitted.queue_item_id().as_str(),
                    "run_id": run_id,
                });
                Ok(status)
            }
        }
    }
}
