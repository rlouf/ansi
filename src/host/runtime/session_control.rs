//! Handles child lifecycle operations within the runtime actor.

use super::{
    ActorState, BTreeMap, BTreeSet, Deserialize, Dispatch, DraftEvent, Event, EventFilter,
    ExecutorLease, ExecutorView, InvocationContext, Map, Path, PathBuf, QueueItemId, QueueLane,
    RuntimeError, Uuid, Value, current_time_ms, executor_views, format_timestamp, next_event_id,
    runtime_identity, terminate_shell_session,
};

#[cfg(test)]
use super::{Arc, CancellationToken};

mod executors;
#[cfg(test)]
pub(super) use executors::open_executor;
use executors::*;
mod questions;
use questions::*;
mod recover;
pub(super) use recover::recover_interrupted_children;
use recover::*;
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

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SessionAction {
    HistoryNotice,
    Ask,
    Questions,
    QuestionShow,
    ClaimInput,
    Answer,
    ExecutionRequests,
    ExecutionAccepted,
    ExecutionStarted,
    ExecutionResult,
    ExecutionCancel,
    #[serde(rename = "_executor_close")]
    ExecutorClose,
    #[serde(rename = "_executor_started")]
    ExecutorStarted,
    #[serde(rename = "_source_done")]
    SourceDone,
    #[serde(rename = "_resume")]
    Resume,
    WaitOn,
    WaitOff,
    Admit,
    Cancel,
    List,
    Show,
    Send,
    Name,
    Fork,
    Bind,
    Command,
    Recover,
}

impl SessionAction {
    fn parse(params: &Map<String, Value>) -> Result<Self, RuntimeError> {
        let action = child_field(params, "action")?;
        serde_json::from_value(Value::String(action.to_owned()))
            .map_err(|_error| RuntimeError::new("unknown job action"))
    }
}

fn child_field<'a>(params: &'a Map<String, Value>, name: &str) -> Result<&'a str, RuntimeError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| RuntimeError::new(format!("job request requires {name}")))
}

fn resolve_session_id(
    dispatch: &Dispatch,
    children: &[crate::host::runtime_services::Delegation],
    action: SessionAction,
    selector: &str,
) -> Result<String, RuntimeError> {
    if action == SessionAction::Answer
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
    if action == SessionAction::Cancel {
        let projection = crate::host::Projection::new(dispatch);
        names = projection.session_names()?;
        for id in projection.first_turns()?.keys() {
            ids.insert(id.clone());
        }
    }
    if ids.contains(selector) {
        return Ok(selector.to_owned());
    }
    let mut selected = None;
    for id in ids {
        if !id.starts_with(selector) && names.get(&id).map(String::as_str) != Some(selector) {
            continue;
        }
        if selected.is_some() {
            return Err(RuntimeError::new(format!(
                "ambiguous session ID {selector:?}; use a longer prefix"
            )));
        }
        selected = Some(id);
    }
    selected.ok_or_else(|| RuntimeError::new(format!("unknown session ID {selector:?}")))
}

/// Whether a request only reads: listing or showing sessions, listing a
/// session's questions, or showing a question without a lease that would
/// make the show a wait-releasing write.
pub(super) fn is_read_action(params: &Map<String, Value>) -> bool {
    match SessionAction::parse(params) {
        Ok(SessionAction::List | SessionAction::Show | SessionAction::Questions) => true,
        Ok(SessionAction::QuestionShow) => params.get("lease").is_none(),
        Ok(_) | Err(_) => false,
    }
}

/// Answers a read-only request from the journal and the executor view.
///
/// The actor and the server's reader pool both call this, so a read sees
/// the same thing whichever path it took.
pub(super) fn session_read(
    dispatch: &Dispatch,
    children: &[crate::host::runtime_services::Delegation],
    executors: &BTreeMap<String, ExecutorView>,
    params: Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let action = SessionAction::parse(&params)?;
    // The selector is judged before the lease, as the actor judges it, so an
    // ambiguous or unknown id is what a caller with a stale lease hears.
    let shown = match action {
        SessionAction::Show => Some(resolve_session_id(
            dispatch,
            children,
            action,
            child_field(&params, "id")?,
        )?),
        _other => None,
    };
    if let Some(token) = params.get("lease").and_then(Value::as_str) {
        let lease = executors
            .get(token)
            .ok_or_else(|| RuntimeError::new("the executor lease is not active"))?;
        if lease.cancelled {
            return Err(RuntimeError::new("the executor lease was cancelled"));
        }
    }
    match action {
        SessionAction::List => {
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
        SessionAction::Show => {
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
        SessionAction::Questions | SessionAction::QuestionShow => question_view(
            dispatch,
            child_field(&params, "id")?,
            action,
            params.get("question_id").and_then(Value::as_str),
        ),
        _write => Err(RuntimeError::new("this session action changes state")),
    }
}

pub(super) fn session_control(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    mut params: Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let action = SessionAction::parse(&params)?;
    let children = state.children(dispatch)?;
    if is_read_action(&params) {
        return session_read(dispatch, &children, &executor_views(state), params);
    }
    if [
        SessionAction::Show,
        SessionAction::Send,
        SessionAction::Cancel,
        SessionAction::Answer,
    ]
    .contains(&action)
    {
        let selector = child_field(&params, "id")?;
        // A first turn names a session that does not exist until it is
        // queued, so its id is taken as given, never as a prefix or a name.
        let id = if action == SessionAction::Send && params.contains_key("agent") {
            selector.parse::<ansi_dispatch::SessionId>()?;
            selector.to_owned()
        } else {
            resolve_session_id(dispatch, &children, action, selector)?
        };
        params.insert("id".to_owned(), Value::String(id));
    }
    let lease = authorize_executor(dispatch, state, action, &mut params)?;
    match action {
        SessionAction::HistoryNotice => {
            let session = child_field(&params, "id")?;
            if lease.is_some()
                || !crate::host::Projection::new(dispatch)
                    .shell_bindings()?
                    .contains_key(session)
            {
                return Err(RuntimeError::new(
                    "history notices belong to registered human shells",
                ));
            }
            let path = child_field(&params, "path")?;
            if !Path::new(path).is_absolute() {
                return Err(RuntimeError::new("a history notice path must be absolute"));
            }
            append_child_fact(
                dispatch,
                "history_notice",
                session,
                session,
                serde_json::json!({"path": path}),
                Some(format!("history-notice:{session}:{path}")),
            )?;
            Ok(serde_json::json!({"registered": true}))
        }
        SessionAction::Ask
        | SessionAction::QuestionShow
        | SessionAction::ClaimInput
        | SessionAction::Answer => {
            question_request(action, dispatch, state, &params, lease.as_ref())
        }
        SessionAction::ExecutionRequests
        | SessionAction::ExecutionAccepted
        | SessionAction::ExecutionStarted
        | SessionAction::ExecutionResult
        | SessionAction::ExecutionCancel => Err(RuntimeError::new(
            "host command staging has been removed; commands execute in the runtime",
        )),
        SessionAction::ExecutorClose => {
            let token = child_field(&params, "lease")?;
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
        SessionAction::ExecutorStarted => {
            let lease = lease.ok_or_else(|| RuntimeError::new("an executor lease is required"))?;
            let pid = params
                .get("pid")
                .and_then(Value::as_u64)
                .ok_or_else(|| RuntimeError::new("the executor has no process"))?;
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
        SessionAction::SourceDone => {
            let lease = lease.ok_or_else(|| RuntimeError::new("an executor lease is required"))?;
            lease
                .source_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(Value::Null)
        }
        SessionAction::Resume => {
            let run = child_field(&params, "run")?;
            Ok(Value::Bool(resume_child_run(dispatch, state, run)?))
        }
        SessionAction::WaitOn | SessionAction::WaitOff => {
            let lease = lease.ok_or_else(|| RuntimeError::new("an executor lease is required"))?;
            let id = child_field(&params, "id")?;
            let waiting = action == SessionAction::WaitOn;
            let waiting = set_executor_waiting(dispatch, state, &lease.token, id, waiting)?;
            let ready = waiting
                || !lease
                    .source_active
                    .load(std::sync::atomic::Ordering::SeqCst)
                || resume_child_run(dispatch, state, &lease.run)?;
            Ok(serde_json::json!({"waiting": waiting, "ready": ready}))
        }
        SessionAction::Admit => {
            if state.stopping.is_some() {
                return Err(RuntimeError::new("the runtime is stopping"));
            }
            admit_child(dispatch, state, &params, &children)
        }
        SessionAction::Cancel => {
            let id = child_field(&params, "id")?;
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
            if let Some(run) = params.get("run").and_then(Value::as_str) {
                let run_id = run.parse::<ansi_dispatch::RunId>()?;
                let reason = params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("explicit run cancellation");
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
            let cascade = params
                .get("cascade")
                .and_then(Value::as_bool)
                .unwrap_or(false);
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
        SessionAction::Show | SessionAction::List | SessionAction::Questions => {
            session_read(dispatch, &children, &executor_views(state), params)
        }
        SessionAction::Name
        | SessionAction::Fork
        | SessionAction::Bind
        | SessionAction::Command
        | SessionAction::Recover => {
            if lease.is_some() {
                return Err(RuntimeError::new(
                    "a fact about a session is stated by its frontend, not by an agent",
                ));
            }
            let session = child_field(&params, "id")?;
            match action {
                SessionAction::Name => name_session(dispatch, session, &params),
                SessionAction::Fork => fork_session(dispatch, session, &params),
                SessionAction::Bind => bind_shell(dispatch, session, &params),
                SessionAction::Command => record_shell_command(dispatch, session, &params),
                _recover => recover_session(dispatch, session),
            }
        }
        SessionAction::Send => {
            let id = child_field(&params, "id")?;
            let delegation = children.iter().find(|child| child.session_id == id);
            {
                if state.stopping.is_some() {
                    return Err(RuntimeError::new("the runtime is stopping"));
                }
                if let Some(lease) = &lease
                    && !delegation
                        .is_some_and(|delegation| delegation.parent_session == lease.session)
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
                    None => child_field(&params, "agent")
                        .map_err(|_missing| RuntimeError::new("the session has no turns"))?
                        .to_owned(),
                };
                let revision_id = match params.get("revision_id").and_then(Value::as_str) {
                    Some(revision_id) if !revision_id.is_empty() => revision_id.to_owned(),
                    _inherited => latest
                        .as_ref()
                        .and_then(|(turn, _event)| turn.project_revision())
                        .ok_or_else(|| RuntimeError::new("the session has no pinned revision"))?
                        .to_owned(),
                };
                let context = match params.get("context") {
                    Some(context) => {
                        if let Some(InvocationContext::Delegated { .. }) =
                            InvocationContext::from_value(Some(context))
                                .map_err(RuntimeError::new)?
                        {
                            return Err(RuntimeError::new("children require validated admission"));
                        }
                        context.as_object().cloned().unwrap_or_default()
                    }
                    None => latest
                        .as_ref()
                        .and_then(|(_turn, event)| event.payload.get("context"))
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                };
                let revision = state
                    .archive
                    .load(&revision_id)?
                    .ok_or_else(|| RuntimeError::new("the session's revision is missing"))?;
                let agent = revision
                    .agent(&agent_slug)
                    .ok_or_else(|| RuntimeError::new("the session's agent is missing"))?;
                let run_id = format!("run-{}", Uuid::new_v4());
                let request = ansi_dispatch::SessionMessageRequest::new(
                    child_field(&params, "text")?,
                    &agent_slug,
                    id.parse::<ansi_dispatch::SessionId>()?,
                    &revision_id,
                    run_id.parse::<ansi_dispatch::RunId>()?,
                )
                .with_context(context)
                .with_lock_keys(agent.locks.clone())
                .with_idempotency_key(format!(
                    "job-send:{id}:{}",
                    params
                        .get("key")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| Uuid::new_v4().to_string())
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
