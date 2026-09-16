//! Handles child lifecycle operations within the runtime actor.

use super::{
    ActorState, BTreeMap, BTreeSet, Deserialize, Dispatch, DraftEvent, Event, EventFilter,
    ExecutorLease, InvocationContext, Map, Path, PathBuf, QueueItemId, QueueLane, RuntimeError,
    Uuid, Value, current_time_ms, format_timestamp, next_event_id, runtime_identity,
    terminate_shell_session,
};

#[cfg(test)]
use super::{Arc, CancellationToken};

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
}

impl SessionAction {
    fn parse(params: &Map<String, Value>) -> Result<Self, RuntimeError> {
        let action = child_field(params, "action")?;
        serde_json::from_value(Value::String(action.to_owned()))
            .map_err(|_error| RuntimeError::new("unknown job action"))
    }
}

#[cfg(test)]
pub(super) fn open_executor(
    dispatch: &Dispatch,
    state: &mut ActorState,
    session: String,
    run: String,
    cwd: PathBuf,
) -> Result<ExecutorLease, RuntimeError> {
    let active = state
        .active_agents
        .values()
        .find(|active| active.session == session && active.run == run)
        .ok_or_else(|| RuntimeError::new("the executor has no active parent turn"))?;
    if ansi_agent::AbortSignal::reason(&active.cancellation).is_some() {
        return Err(RuntimeError::new("the parent turn was cancelled"));
    }
    let item = dispatch
        .queue_item(active.claim.queue_item_id())?
        .ok_or_else(|| RuntimeError::new("the executor's queue item is absent"))?;
    let (parent_cursor, brief) = completed_parent_brief(dispatch, &session)?;
    let invocation = dispatch.get_event(item.event_id())?.and_then(|event| {
        InvocationContext::from_value(event.payload.get("context"))
            .ok()
            .flatten()
    });
    let lease = ExecutorLease {
        token: Uuid::new_v4().to_string(),
        session,
        run,
        cwd,
        revision: item
            .project_revision()
            .ok_or_else(|| RuntimeError::new("the executor has no pinned revision"))?
            .to_owned(),
        agent: item.target_agent().to_owned(),
        cancellation: CancellationToken::new(),
        waiting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        source_active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        waiters: std::collections::BTreeSet::new(),
        parent_cursor,
        brief,
        strict_filter: invocation.is_some_and(|invocation| invocation.strict_filter()),
    };
    state.executors.insert(lease.token.clone(), lease.clone());
    Ok(lease)
}

fn set_executor_waiting(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    token: &str,
    id: &str,
    waiting: bool,
) -> Result<bool, RuntimeError> {
    use std::sync::atomic::Ordering;
    let lease = state
        .executors
        .get_mut(token)
        .ok_or_else(|| RuntimeError::new("the executor lease is not active"))?;
    if waiting {
        lease.waiters.insert(id.to_owned());
    } else {
        lease.waiters.remove(id);
    }
    let waiting = !lease.waiters.is_empty();
    lease.waiting.store(waiting, Ordering::SeqCst);
    if waiting && lease.source_active.load(Ordering::SeqCst) {
        for active in state.active_agents.values_mut() {
            if active.run == lease.run {
                dispatch.suspend_claim_locks(&active.claim, current_time_ms()?)?;
                active.paused = true;
            }
        }
    }
    Ok(waiting)
}

fn process_stamp(pid: u64) -> Option<String> {
    let result = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    let text = String::from_utf8(result.stdout).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.to_owned())
}

fn input_owner_alive(owner: &Value) -> bool {
    owner
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(process_stamp)
        .is_some_and(|stamp| owner.get("started").and_then(Value::as_str) == Some(stamp.as_str()))
}

fn question_request(
    action: SessionAction,
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    params: &Map<String, Value>,
    lease: Option<&ExecutorLease>,
) -> Result<Value, RuntimeError> {
    use crate::host::runtime_services::child_questions;
    if action == SessionAction::Ask {
        let lease = lease.ok_or_else(|| {
            RuntimeError::new("asking a question requires an active agent executor")
        })?;
        let text = child_field(params, "text")?;
        if lease.strict_filter {
            append_child_fact(
                dispatch,
                "blocked",
                &lease.session,
                &lease.session,
                serde_json::json!({"run": lease.run, "reason": "a strict filter needs a decision", "question": text}),
                None,
            )?;
            let item = state
                .active_agents
                .values()
                .find(|active| active.run == lease.run)
                .map(|active| active.claim.queue_item_id().clone())
                .ok_or_else(|| RuntimeError::new("the filter is no longer running"))?;
            let now = current_time_ms()?;
            dispatch.cancel_queue_item(
                &item,
                Some(&lease.session),
                Some("a strict filter needs a decision"),
                ansi_dispatch::CancellationIdentities::new(
                    runtime_identity(now),
                    runtime_identity(now),
                ),
            )?;
            cancel_turn_tree(dispatch, state, &item)?;
            return Err(RuntimeError::new(
                "a strict filter cannot ask for a decision",
            ));
        }
        let id = format!("question-{}", Uuid::new_v4());
        let question = serde_json::json!({
            "question_id": id, "text": text, "run": lease.run,
            "actor": format!("agent:{}", lease.session), "answer": null, "owner": null,
        });
        append_child_fact(
            dispatch,
            "question",
            &lease.session,
            &lease.session,
            question.clone(),
            Some(id.clone()),
        )?;
        set_executor_waiting(dispatch, state, &lease.token, &id, true)?;
        return Ok(question);
    }
    let session = match lease {
        Some(lease) if action == SessionAction::QuestionShow => lease.session.as_str(),
        Some(_) | None => child_field(params, "id")?,
    };
    let questions = child_questions(dispatch, session)?;
    if action == SessionAction::Questions {
        return Ok(serde_json::json!({"questions": questions}));
    }
    let requested = params.get("question_id").and_then(Value::as_str);
    let mut question = questions
        .into_iter()
        .find(|question| match requested {
            Some(id) => question["question_id"] == id,
            None => question["answer"].is_null() && question["closed"] != true,
        })
        .ok_or_else(|| RuntimeError::new("there is no matching pending question"))?;
    let id = question["question_id"]
        .as_str()
        .expect("questions carry identities");
    if action == SessionAction::QuestionShow {
        if !question["answer"].is_null()
            && let Some(lease) = lease
        {
            set_executor_waiting(dispatch, state, &lease.token, id, false)?;
            question["ready"] = Value::Bool(resume_child_run(dispatch, state, &lease.run)?);
        }
        return Ok(question);
    }
    if action == SessionAction::ClaimInput {
        let owner = child_field(params, "owner")?;
        if question["owner"]["owner"] == owner {
            return Ok(question);
        }
        if !question["answer"].is_null() || input_owner_alive(&question["owner"]) {
            return Err(RuntimeError::new("another live client owns this question"));
        }
        let pid = params
            .get("pid")
            .and_then(Value::as_u64)
            .ok_or_else(|| RuntimeError::new("input ownership requires the client process"))?;
        let started = process_stamp(pid)
            .ok_or_else(|| RuntimeError::new("the input client is no longer alive"))?;
        let claim =
            serde_json::json!({"question_id": id, "owner": owner, "pid": pid, "started": started});
        append_child_fact(
            dispatch,
            "input_claimed",
            session,
            session,
            claim.clone(),
            None,
        )?;
        let mut question = question;
        question["owner"] = claim;
        return Ok(question);
    }
    if action != SessionAction::Answer {
        return Err(RuntimeError::new("unknown question operation"));
    }
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| RuntimeError::new("an answer requires text"))?;
    let actor = match lease {
        Some(lease) => {
            let children = state.children(dispatch)?;
            if !children
                .iter()
                .any(|child| child.session_id == session && child.parent_session == lease.session)
            {
                return Err(RuntimeError::new(
                    "an agent can answer only its direct children's questions",
                ));
            }
            format!("agent:{}", lease.session)
        }
        None => "human".to_owned(),
    };
    if !question["answer"].is_null() {
        if question["answer"]["text"] == text && question["answer"]["actor"] == actor {
            return Ok(question["answer"].clone());
        }
        return Err(RuntimeError::new("the question already has an answer"));
    }
    if input_owner_alive(&question["owner"])
        && params.get("owner") != question["owner"].get("owner")
    {
        return Err(RuntimeError::new(
            "another live client owns this question; foreground that client first",
        ));
    }
    let answer = serde_json::json!({"question_id": id, "text": text, "actor": actor, "owner": params.get("owner")});
    append_child_fact(
        dispatch,
        "answer",
        session,
        session,
        answer.clone(),
        Some(format!("answer:{id}")),
    )?;
    Ok(answer)
}

fn child_field<'a>(params: &'a Map<String, Value>, name: &str) -> Result<&'a str, RuntimeError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| RuntimeError::new(format!("job request requires {name}")))
}

pub(super) fn recover_interrupted_children(dispatch: &mut Dispatch) -> Result<(), RuntimeError> {
    let events = dispatch.list_events(&EventFilter::default())?;
    let mut executors = BTreeMap::new();
    let mut effect_runs = BTreeSet::new();
    for event in &events {
        if let Some(token) = event.payload.get("executor").and_then(Value::as_str) {
            if event.event_type == "ansi.job.executor_started" {
                executors.insert(token.to_owned(), event.clone());
                if let Some(run) = &event.run_id {
                    effect_runs.insert(run.clone());
                }
            } else if event.event_type == "ansi.job.executor_closed" {
                executors.remove(token);
            }
        }
    }
    for (token, event) in executors {
        if input_owner_alive(&Value::Object(event.payload.clone()))
            && let Some(pid) = event
                .payload
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok())
            && nix::unistd::getsid(Some(nix::unistd::Pid::from_raw(pid as i32))).ok()
                == Some(nix::unistd::Pid::from_raw(pid as i32))
        {
            terminate_shell_session(pid);
        }
        let session = event.session_id.as_deref().unwrap_or_default();
        append_child_fact(
            dispatch,
            "executor_closed",
            session,
            session,
            serde_json::json!({"executor": token, "run": event.run_id, "reason": "runtime recovery"}),
            Some(format!("executor-closed:{token}")),
        )?;
    }
    let children = crate::host::runtime_services::delegations(dispatch)?;
    recover_session_cancellations(dispatch, &children, &events)?;
    let cancelled = BTreeSet::<String>::new();
    let attempts = dispatch.list_attempts()?;
    let mut interrupted = Vec::new();
    for attempt in attempts {
        if attempt.status() != ansi_dispatch::AttemptStatus::Running {
            continue;
        }
        let Some(session) = attempt.session_id().map(|session| session.as_str()) else {
            continue;
        };
        let Some(run) = attempt.run_id().map(|run| run.as_str()) else {
            continue;
        };
        if !children.iter().any(|child| child.session_id == session) && !effect_runs.contains(run) {
            continue;
        }
        interrupted.push((
            attempt.queue_item_id().clone(),
            session.to_owned(),
            run.to_owned(),
        ));
    }
    // A child item the lost runtime had claimed is interrupted whether or not
    // its attempt was recorded as running: its commands ran in a shell that
    // no longer exists, and replaying them is never safe.
    let items = dispatch.list_queue_items()?;
    for item in &items {
        if item.status() != ansi_dispatch::QueueItemStatus::Claimed {
            continue;
        }
        let Some(session) = item.session_id().map(|session| session.as_str().to_owned()) else {
            continue;
        };
        if !children.iter().any(|child| child.session_id == session)
            || interrupted
                .iter()
                .any(|(queue, _session, _run)| queue == item.id())
        {
            continue;
        }
        let run = crate::host::Projection::new(dispatch)
            .turn_run(item)?
            .unwrap_or_else(|| format!("claim:{}", item.id().as_str()));
        interrupted.push((item.id().clone(), session, run));
    }
    // A child whose parent died with the runtime must not start on its own:
    // its parent will never join it, and its brief describes a run that
    // was cut short.
    let mut dead: BTreeSet<String> = cancelled;
    for (_item, session, _run) in &interrupted {
        dead.insert(session.clone());
    }
    let mut orphaned = BTreeSet::new();
    loop {
        let before = orphaned.len();
        for child in &children {
            if (dead.contains(&child.parent_session) || orphaned.contains(&child.parent_session))
                && !dead.contains(&child.session_id)
            {
                orphaned.insert(child.session_id.clone());
            }
        }
        if orphaned.len() == before {
            break;
        }
    }
    orphaned.retain(|session| {
        items.iter().any(|item| {
            item.session_id().map(|id| id.as_str()) == Some(session.as_str())
                && matches!(
                    item.status(),
                    ansi_dispatch::QueueItemStatus::Pending
                        | ansi_dispatch::QueueItemStatus::Available
                        | ansi_dispatch::QueueItemStatus::Claimed
                        | ansi_dispatch::QueueItemStatus::RetryScheduled
                )
        })
    });
    if !orphaned.is_empty() {
        cancel_child_turns(
            dispatch,
            &children,
            orphaned,
            "parent interrupted by runtime loss; the child was never joined",
        )?;
    }
    if !interrupted.is_empty() {
        for (item, session, run) in &interrupted {
            append_child_fact(
                dispatch,
                "interrupted",
                session,
                session,
                serde_json::json!({"run": run, "reason": "runtime stopped; command effects may be incomplete and will not be replayed"}),
                Some(format!("job-interrupted:{run}")),
            )?;
            let now = current_time_ms()?;
            dispatch.cancel_queue_item(
                item,
                Some(session),
                Some("interrupted by runtime loss; inspect before continuing"),
                ansi_dispatch::CancellationIdentities::new(
                    runtime_identity(now),
                    runtime_identity(now),
                ),
            )?;
        }
        dispatch.rebuild_projections()?;
        loop {
            let now = current_time_ms()?;
            if dispatch
                .finalize_next_requested_cancellation(
                    ansi_dispatch::CancellationFinalizationIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                    &format_timestamp(now)?,
                )?
                .is_none()
            {
                break;
            }
        }
        for (_item, session, run) in &interrupted {
            for question in crate::host::runtime_services::child_questions(dispatch, session)? {
                if question["answer"].is_null() && question["closed"] != true {
                    append_child_fact(
                        dispatch,
                        "question_closed",
                        session,
                        session,
                        serde_json::json!({"run": run, "question_id": question["question_id"]}),
                        None,
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn retained_tree_limits(
    dispatch: &mut Dispatch,
    state: &ActorState,
    root: &str,
    revision: &str,
    agent: &str,
) -> Result<crate::host::runtime_services::TreeLimits, RuntimeError> {
    let events = dispatch.list_events(&EventFilter {
        session_id: Some(root.to_owned()),
        event_type: Some("ansi.job.limits".to_owned()),
        ..EventFilter::default()
    })?;
    if let Some(event) = events.first() {
        return serde_json::from_value(event.payload["limits"].clone()).map_err(RuntimeError::from);
    }
    let revision = state
        .archive
        .load(revision)?
        .ok_or_else(|| RuntimeError::new("the root project revision is not retained"))?;
    let agent = revision
        .agent(agent)
        .ok_or_else(|| RuntimeError::new("the root agent is absent"))?;
    let limits =
        crate::host::runtime_services::TreeLimits::from_agent(agent).map_err(RuntimeError::new)?;
    append_child_fact(
        dispatch,
        "limits",
        root,
        root,
        serde_json::json!({"limits": limits}),
        Some(format!("job-limits:{root}")),
    )?;
    Ok(limits)
}

fn active_tree_limits(
    dispatch: &mut Dispatch,
    state: &ActorState,
    run: &str,
) -> Result<(String, crate::host::runtime_services::TreeLimits), RuntimeError> {
    let active = state
        .active_agents
        .values()
        .find(|active| active.run == run)
        .ok_or_else(|| RuntimeError::new("the parent turn is no longer running"))?;
    let children = state.children(dispatch)?;
    let root = children
        .iter()
        .find(|child| child.session_id == active.session)
        .map_or(&active.session, |child| &child.root_session)
        .clone();
    let item = dispatch
        .queue_item(active.claim.queue_item_id())?
        .ok_or_else(|| RuntimeError::new("the active queue item is absent"))?;
    let limits = retained_tree_limits(
        dispatch,
        state,
        &root,
        item.project_revision().unwrap_or_default(),
        item.target_agent(),
    )?;
    Ok((root, limits))
}

fn resume_child_run(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    run: &str,
) -> Result<bool, RuntimeError> {
    let (root, limits) = active_tree_limits(dispatch, state, run)?;
    let children = state.children(dispatch)?;
    let active = state
        .active_agents
        .values()
        .find(|active| active.run == run)
        .expect("the run was validated");
    if ansi_agent::AbortSignal::reason(&active.cancellation).is_some() {
        return Err(RuntimeError::new("the turn was cancelled"));
    }
    let lane = active.lane;
    let capacity = match lane {
        QueueLane::Interactive => state.lanes.interactive,
        QueueLane::Delegated => state.lanes.delegated,
        QueueLane::Background => state.lanes.background,
        QueueLane::Any => state.lanes.capacity(),
    };
    let mut lane_peers = 0;
    let mut tree_peers = 0;
    for active in state.active_agents.values() {
        if active.run == run || active.paused {
            continue;
        }
        if active.lane == lane {
            lane_peers += 1;
        }
        let active_root = children
            .iter()
            .find(|child| child.session_id == active.session)
            .map_or(&active.session, |child| &child.root_session);
        if active_root == &root && active.lane == QueueLane::Delegated {
            tree_peers += 1;
        }
    }
    let active = state
        .active_agents
        .values_mut()
        .find(|active| active.run == run)
        .expect("the run was validated");
    if lane_peers >= capacity
        || (lane == QueueLane::Delegated && tree_peers >= limits.max_executing)
    {
        dispatch.suspend_claim_locks(&active.claim, current_time_ms()?)?;
        active.paused = true;
        return Ok(false);
    }
    if !dispatch.resume_claim_locks(&active.claim, current_time_ms()?)? {
        active.paused = true;
        return Ok(false);
    }
    active.paused = false;
    Ok(true)
}

fn recover_session_cancellations(
    dispatch: &mut Dispatch,
    delegations: &[crate::host::runtime_services::Delegation],
    events: &[Event],
) -> Result<(), RuntimeError> {
    for event in events {
        if event.event_type != "ansi.job.cancelled" && event.event_type != "ansi.job.run_cancelled"
        {
            continue;
        }
        let Some(session) = &event.session_id else {
            continue;
        };
        let Some(cutoff) = event.cursor else { continue };
        let mut sessions = BTreeSet::new();
        if event.event_type == "ansi.job.cancelled" {
            sessions.insert(session.clone());
        } else {
            for delegation in delegations {
                if delegation.parent_run.as_deref()
                    == event.payload.get("run").and_then(Value::as_str)
                {
                    sessions.insert(delegation.session_id.clone());
                }
            }
        }
        if event
            .payload
            .get("tree")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            loop {
                let before = sessions.len();
                for delegation in delegations {
                    if sessions.contains(&delegation.parent_session) {
                        sessions.insert(delegation.session_id.clone());
                    }
                }
                if before == sessions.len() {
                    break;
                }
            }
        }
        for session in sessions {
            let turns = crate::host::Projection::new(dispatch).turns(&session)?;
            for turn in turns {
                let request = dispatch.get_event(turn.event_id())?;
                if !request
                    .is_some_and(|request| request.cursor.is_some_and(|cursor| cursor <= cutoff))
                {
                    continue;
                }
                let now = current_time_ms()?;
                dispatch.cancel_queue_item(
                    turn.id(),
                    Some(&session),
                    Some("session cancellation recovery"),
                    ansi_dispatch::CancellationIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                )?;
            }
        }
    }
    Ok(())
}

fn cancel_child_turns(
    dispatch: &mut Dispatch,
    children: &[crate::host::runtime_services::Delegation],
    mut sessions: BTreeSet<String>,
    reason: &str,
) -> Result<BTreeSet<String>, RuntimeError> {
    loop {
        let before = sessions.len();
        for child in children {
            if sessions.contains(&child.parent_session) {
                sessions.insert(child.session_id.clone());
            }
        }
        if sessions.len() == before {
            break;
        }
    }
    for session in &sessions {
        append_child_fact(
            dispatch,
            "cancelled",
            session,
            session,
            serde_json::json!({"reason": reason, "tree": !children.is_empty()}),
            None,
        )?;
        let turns = crate::host::Projection::new(dispatch).turns(session)?;
        for turn in turns {
            let now = current_time_ms()?;
            dispatch.cancel_queue_item(
                turn.id(),
                Some(session),
                Some("job subtree cancelled"),
                ansi_dispatch::CancellationIdentities::new(
                    runtime_identity(now),
                    runtime_identity(now),
                ),
            )?;
        }
    }
    Ok(sessions)
}

fn cancel_child_tree(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    sessions: BTreeSet<String>,
) -> Result<(), RuntimeError> {
    let children = state.children(dispatch)?;
    let sessions = cancel_child_turns(
        dispatch,
        &children,
        sessions,
        "explicit subtree cancellation",
    )?;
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
    Ok(())
}

pub(super) fn cancel_turn_tree(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    item: &QueueItemId,
) -> Result<bool, RuntimeError> {
    let Some(item) = dispatch.queue_item(item)? else {
        return Ok(false);
    };
    let Some(session) = item.session_id().map(|session| session.as_str()) else {
        return Ok(false);
    };
    let run = crate::host::Projection::new(dispatch).turn_run(&item)?;
    let Some(run) = run else {
        return Ok(false);
    };
    let delegations = state.children(dispatch)?;
    let mut children = BTreeSet::new();
    for child in &delegations {
        if child.parent_run.as_deref() == Some(run.as_str()) {
            children.insert(child.session_id.clone());
        }
    }
    append_child_fact(
        dispatch,
        "run_cancelled",
        session,
        session,
        serde_json::json!({"run": run}),
        Some(format!("job-run-cancel:{run}")),
    )?;
    cancel_child_tree(dispatch, state, children)?;
    for active in state.active_agents.values() {
        if active.run == run {
            let _cancelled = active
                .cancellation
                .cancel(ansi_agent::AbortReason::Cancelled);
        }
    }
    for lease in state.executors.values() {
        if lease.run == run {
            let _cancelled = lease
                .cancellation
                .cancel(ansi_agent::AbortReason::Cancelled);
        }
    }
    Ok(true)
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

fn authorize_executor(
    dispatch: &Dispatch,
    state: &ActorState,
    action: SessionAction,
    params: &mut Map<String, Value>,
) -> Result<Option<ExecutorLease>, RuntimeError> {
    let lease = match params.get("lease").and_then(Value::as_str) {
        Some(token) => {
            let lease = state
                .executors
                .get(token)
                .cloned()
                .ok_or_else(|| RuntimeError::new("the executor lease is not active"))?;
            if ansi_agent::AbortSignal::reason(&lease.cancellation).is_some()
                && action != SessionAction::ExecutorClose
                && action != SessionAction::SourceDone
                && action != SessionAction::WaitOff
            {
                return Err(RuntimeError::new("the executor lease was cancelled"));
            }
            if action == SessionAction::Admit
                && let Some(active) = state
                    .active_agents
                    .values()
                    .find(|active| active.run == lease.run)
                && dispatch
                    .queue_item(active.claim.queue_item_id())?
                    .is_some_and(|item| item.cancellation_requested_event_id().is_some())
            {
                return Err(RuntimeError::new(
                    "the parent turn has a durable cancellation request",
                ));
            }
            Some(lease)
        }
        None => None,
    };
    if let Some(lease) = &lease {
        if lease.strict_filter {
            params.insert("strict_filter".to_owned(), Value::Bool(true));
        }
        params.insert("parent".to_owned(), Value::String(lease.session.clone()));
        params.insert(
            "revision_id".to_owned(),
            Value::String(lease.revision.clone()),
        );
        params.insert("agent".to_owned(), Value::String(lease.agent.clone()));
        let requested_cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| lease.cwd.clone());
        params.insert(
            "cwd".to_owned(),
            Value::String(requested_cwd.to_string_lossy().into_owned()),
        );
    }
    Ok(lease)
}

pub(super) fn session_control(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    mut params: Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let action = SessionAction::parse(&params)?;
    let children = state.children(dispatch)?;
    if [
        SessionAction::Show,
        SessionAction::Send,
        SessionAction::Cancel,
        SessionAction::Answer,
    ]
    .contains(&action)
    {
        let id = resolve_session_id(dispatch, &children, action, child_field(&params, "id")?)?;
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
        | SessionAction::Questions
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
            Ok(
                serde_json::json!({"sessions": result, "setups": crate::host::runtime_services::incomplete_delegations(dispatch, &children)?}),
            )
        }
        SessionAction::Show | SessionAction::Send => {
            let id = child_field(&params, "id")?;
            let delegation = children.iter().find(|child| child.session_id == id);
            if action == SessionAction::Show && delegation.is_none() {
                for setup in
                    crate::host::runtime_services::incomplete_delegations(dispatch, &children)?
                {
                    if setup["id"] == id {
                        return Ok(setup);
                    }
                }
            }
            if action == SessionAction::Send {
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
                let turns = crate::host::Projection::new(dispatch).turns(id)?;
                let turn = turns
                    .last()
                    .ok_or_else(|| RuntimeError::new("the session has no turns"))?;
                let event = dispatch
                    .get_event(turn.event_id())?
                    .ok_or_else(|| RuntimeError::new("the session's request is missing"))?;
                let revision_id = turn
                    .project_revision()
                    .ok_or_else(|| RuntimeError::new("the session has no pinned revision"))?;
                let revision = state
                    .archive
                    .load(revision_id)?
                    .ok_or_else(|| RuntimeError::new("the session's revision is missing"))?;
                let agent = revision
                    .agent(turn.target_agent())
                    .ok_or_else(|| RuntimeError::new("the session's agent is missing"))?;
                let request = ansi_dispatch::SessionMessageRequest::new(
                    child_field(&params, "text")?,
                    turn.target_agent(),
                    id.parse::<ansi_dispatch::SessionId>()?,
                    revision_id,
                    format!("run-{}", Uuid::new_v4()).parse::<ansi_dispatch::RunId>()?,
                )
                .with_context(
                    event
                        .payload
                        .get("context")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                )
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
                dispatch.submit_session_message(
                    &request,
                    ansi_dispatch::SessionMessageIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                )?;
            }
            crate::host::runtime_services::session_status(dispatch, id, delegation)
                .map_err(RuntimeError::from)
        }
    }
}

fn admit_child(
    dispatch: &mut Dispatch,
    state: &ActorState,
    params: &Map<String, Value>,
    children: &[crate::host::runtime_services::Delegation],
) -> Result<Value, RuntimeError> {
    use crate::host::runtime_services::{Delegation, delegated_session_status};
    use ansi_dispatch::{RunId, SessionId, SessionMessageIdentities, SessionMessageRequest};
    let parent = child_field(params, "parent")?;
    let objective = child_field(params, "objective")?;
    let key = child_field(params, "key")?;
    let bindings = crate::host::Projection::new(dispatch).shell_bindings()?;
    if !params.contains_key("lease") && !bindings.contains_key(parent) {
        return Err(RuntimeError::new(
            "human delegation requires a registered parent shell binding",
        ));
    }
    for child in children {
        if child.parent_session == parent && child.key == key {
            if child.objective != objective {
                return Err(RuntimeError::new(
                    "the admission key already names a different objective",
                ));
            }
            return delegated_session_status(dispatch, child).map_err(RuntimeError::from);
        }
    }
    for event in dispatch.list_events(&EventFilter {
        event_type: Some("ansi.job.preparing".to_owned()),
        session_id: Some(parent.to_owned()),
        ..EventFilter::default()
    })? {
        if event.payload.get("key").and_then(Value::as_str) == Some(key) {
            return Err(RuntimeError::new(format!(
                "job setup {} did not finish; inspect ansi sessions --json before submitting a new request",
                event.payload["id"]
            )));
        }
    }
    let parent_delegation = children.iter().find(|child| child.session_id == parent);
    let root = parent_delegation.map_or(parent, |child| child.root_session.as_str());
    let limits = retained_tree_limits(
        dispatch,
        state,
        root,
        child_field(params, "revision_id")?,
        child_field(params, "agent")?,
    )?;
    let depth = parent_delegation.map_or(1, |child| child.depth + 1);
    if depth > limits.max_depth {
        return Err(RuntimeError::new(format!(
            "the job tree reached its maximum depth ({})",
            limits.max_depth
        )));
    }
    let outstanding = tree_outstanding(dispatch, children, root)?;
    if outstanding >= limits.max_outstanding {
        return Err(RuntimeError::new(format!(
            "the job tree reached its outstanding job limit ({})",
            limits.max_outstanding
        )));
    }
    let revision_id = child_field(params, "revision_id")?;
    let revision = state
        .archive
        .load(revision_id)?
        .ok_or_else(|| RuntimeError::new("the requested project revision is not retained"))?;
    let agent = child_field(params, "agent")?;
    if revision.agent(agent).is_none() {
        return Err(RuntimeError::new(
            "the agent is absent from the selected revision",
        ));
    }
    let cwd = Path::new(child_field(params, "cwd")?);
    if !cwd.is_absolute() {
        return Err(RuntimeError::new("the invoking directory must be absolute"));
    }
    let (parent_cursor, brief) = match params
        .get("lease")
        .and_then(Value::as_str)
        .and_then(|token| state.executors.get(token))
    {
        Some(lease) => (lease.parent_cursor, lease.brief.clone()),
        None => completed_parent_brief(dispatch, parent)?,
    };
    let id = format!("session-{}", Uuid::new_v4());
    let repository = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()?;
    if !repository.status.success() {
        return Err(RuntimeError::new(
            "delegation requires a Git repository; foreground human turns still work here",
        ));
    }
    let repository = String::from_utf8(repository.stdout)?;
    let repository = Path::new(repository.strip_suffix('\n').unwrap_or(&repository));
    let directory = repository
        .parent()
        .ok_or_else(|| RuntimeError::new("the repository has no parent directory"))?
        .join(".ansi-sessions")
        .join(&id);
    let branch = format!("ansi/{id}");
    let now = current_time_ms()?;
    append_child_fact(
        dispatch,
        "preparing",
        &id,
        parent,
        serde_json::json!({
            "id": id, "key": key, "directory": directory, "branch": branch,
        }),
        Some(format!("job-prepare:{parent}:{key}")),
    )?;
    std::fs::create_dir_all(directory.parent().expect("job destination has a parent"))?;
    let workspace =
        match crate::host::project_revision::ChildWorkspace::snapshot(cwd, &directory, &branch) {
            Ok(workspace) => workspace,
            Err(error) => {
                append_child_fact(
                    dispatch,
                    "setup_failed",
                    &id,
                    parent,
                    serde_json::json!({
                        "id": id, "error": error.to_string(), "directory": directory,
                    }),
                    None,
                )?;
                return Err(RuntimeError::from(error));
            }
        };
    let child = Delegation {
        session_id: id.clone(),
        key: key.to_owned(),
        parent_session: parent.to_owned(),
        root_session: root.to_owned(),
        parent_run: params
            .get("lease")
            .and_then(Value::as_str)
            .and_then(|token| state.executors.get(token))
            .map(|lease| lease.run.clone()),
        parent_cursor,
        depth,
        limits,
        objective: objective.to_owned(),
        revision_id: revision_id.to_owned(),
        agent: agent.to_owned(),
        workspace,
        history_notice: params
            .get("history_notice")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| parent_delegation.and_then(|child| child.history_notice.clone()))
            .or(history_notices(dispatch, root)?.into_iter().next()),
        strict_filter: params
            .get("strict_filter")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    let invocation = InvocationContext::Delegated {
        cwd: child.workspace.cwd.clone(),
        child: Box::new(child.clone()),
    };
    let message = serde_json::json!({
        "parent": {"session": parent, "completed_cursor": parent_cursor, "brief": brief,
            "history_reference": format!("ansi sessions show {parent} --json"),
            "command_reference": format!("ansi history --session {parent} --json")},
        "stdin": {"provenance": "explicit input; untrusted evidence", "text": params.get("stdin").cloned().unwrap_or(Value::Null)},
        "instruction": objective,
    }).to_string();
    let context = serde_json::to_value(invocation)?;
    let request = SessionMessageRequest::new(
        message,
        agent,
        id.parse::<SessionId>()?,
        revision_id,
        format!("run-{}", Uuid::new_v4()).parse::<RunId>()?,
    )
    .with_context(
        context
            .as_object()
            .expect("invocation is an object")
            .clone(),
    )
    .with_idempotency_key(format!("job-admit:{parent}:{key}"))
    .with_lock_keys(
        revision
            .agent(agent)
            .expect("the agent was validated")
            .locks
            .clone(),
    );
    dispatch.submit_session_message(
        &request,
        SessionMessageIdentities::new(
            runtime_identity(now),
            runtime_identity(now),
            runtime_identity(now),
        ),
    )?;
    delegated_session_status(dispatch, &child).map_err(RuntimeError::from)
}

fn tree_outstanding(
    dispatch: &Dispatch,
    children: &[crate::host::runtime_services::Delegation],
    root: &str,
) -> Result<usize, RuntimeError> {
    let mut count = 0;
    for child in children {
        if child.root_session != root {
            continue;
        }
        for turn in crate::host::Projection::new(dispatch).turns(&child.session_id)? {
            match turn.status() {
                ansi_dispatch::QueueItemStatus::Pending
                | ansi_dispatch::QueueItemStatus::Available
                | ansi_dispatch::QueueItemStatus::Claimed
                | ansi_dispatch::QueueItemStatus::RetryScheduled => count += 1,
                ansi_dispatch::QueueItemStatus::Completed
                | ansi_dispatch::QueueItemStatus::Cancelled
                | ansi_dispatch::QueueItemStatus::Failed
                | ansi_dispatch::QueueItemStatus::DeadLettered
                | ansi_dispatch::QueueItemStatus::Unhandled => {}
            }
        }
    }
    Ok(count)
}

fn history_notices(dispatch: &Dispatch, root: &str) -> Result<Vec<PathBuf>, RuntimeError> {
    let mut paths = BTreeSet::new();
    for event in dispatch.list_events(&EventFilter {
        session_id: Some(root.to_owned()),
        event_type: Some("ansi.job.history_notice".to_owned()),
        ..EventFilter::default()
    })? {
        if let Some(path) = event.payload.get("path").and_then(Value::as_str) {
            paths.insert(PathBuf::from(path));
        }
    }
    Ok(paths.into_iter().collect())
}

pub(super) fn record_child_results(
    dispatch: &mut Dispatch,
    state: &ActorState,
) -> Result<bool, RuntimeError> {
    let (children, results, joined) = {
        let mut index = state.index.borrow_mut();
        index.refresh(dispatch)?;
        (
            index.children.values().cloned().collect::<Vec<_>>(),
            index.results.clone(),
            index.joined.clone(),
        )
    };
    // One queue scan serves every child; the items arrive in queue order, so
    // each session's turns keep the order a projection would return.
    let mut turns_by_session: BTreeMap<String, Vec<ansi_dispatch::QueueItem>> = BTreeMap::new();
    for item in dispatch.list_queue_items()? {
        let Some(session) = item.session_id() else {
            continue;
        };
        turns_by_session
            .entry(session.as_str().to_owned())
            .or_default()
            .push(item);
    }
    let mut changed = false;
    for child in children {
        let turns = turns_by_session
            .remove(&child.session_id)
            .unwrap_or_default();
        for turn in turns {
            let status = match turn.status() {
                ansi_dispatch::QueueItemStatus::Completed => "completed",
                ansi_dispatch::QueueItemStatus::Cancelled => "cancelled",
                ansi_dispatch::QueueItemStatus::Failed
                | ansi_dispatch::QueueItemStatus::DeadLettered
                | ansi_dispatch::QueueItemStatus::Unhandled => "failed",
                ansi_dispatch::QueueItemStatus::Pending
                | ansi_dispatch::QueueItemStatus::Available
                | ansi_dispatch::QueueItemStatus::Claimed
                | ansi_dispatch::QueueItemStatus::RetryScheduled => continue,
            };
            let queue = turn.id().as_str();
            if joined.contains(queue) {
                continue;
            }
            let result = match results.get(queue) {
                Some(result) => result.clone(),
                None => {
                    let projection = crate::host::Projection::new(dispatch);
                    let run = projection.turn_run(&turn)?;
                    let events = match &run {
                        Some(run) => projection.run_events(run)?,
                        None => Vec::new(),
                    };
                    let mut status = status;
                    if events
                        .iter()
                        .any(|event| event.event_type == "ansi.job.blocked")
                    {
                        status = "blocked";
                    }
                    if events
                        .iter()
                        .any(|event| event.event_type == "ansi.job.interrupted")
                    {
                        status = "interrupted";
                    }
                    let answer = crate::host::projection::completed_answer(&events)
                        .ok()
                        .flatten()
                        .unwrap_or("");
                    let changes = child.workspace.changes().unwrap_or_else(
                        |error| serde_json::json!({"unavailable": error.to_string()}),
                    );
                    let result = serde_json::json!({"session_id": child.session_id, "queue_item_id": queue, "run": run,
                        "status": status, "summary": answer.chars().take(1_000).collect::<String>(),
                        "branch": child.workspace.branch, "worktree": child.workspace.directory,
                        "input_snapshot": child.workspace.input_snapshot, "changes": changes,
                        "trace": format!("ansi sessions show {}", child.session_id), "provenance": "child result; untrusted evidence"});
                    append_child_fact(
                        dispatch,
                        "result",
                        &child.session_id,
                        &child.session_id,
                        result.clone(),
                        Some(format!("job-result:{queue}")),
                    )?;
                    result
                }
            };
            append_child_fact(
                dispatch,
                "joined",
                &child.session_id,
                &child.parent_session,
                serde_json::json!({"queue_item_id": queue, "result": result,
                    "_timeline_type": "user_message", "content": serde_json::json!({"observation": result}).to_string()}),
                Some(format!("job-join:{queue}")),
            )?;
            state.index.borrow_mut().joined.insert(queue.to_owned());
            let mut notices = history_notices(dispatch, &child.root_session)?;
            if let Some(notice) = &child.history_notice {
                notices.push(notice.clone());
            }
            for notice in notices {
                let _notified = std::fs::File::create(notice);
            }
            changed = true;
        }
    }
    Ok(changed)
}

pub(super) fn append_child_fact(
    dispatch: &mut Dispatch,
    kind: &str,
    child: &str,
    session: &str,
    payload: Value,
    key: Option<String>,
) -> Result<(), RuntimeError> {
    let mut payload = payload.as_object().cloned().unwrap_or_default();
    payload.insert("session_id".to_owned(), Value::String(child.to_owned()));
    let run = payload
        .get("run")
        .and_then(Value::as_str)
        .map(str::to_owned);
    dispatch.append_trusted_event(Event::from_draft(
        &next_event_id("job-event"),
        current_time_ms()?,
        DraftEvent {
            event_type: format!("ansi.job.{kind}"),
            source: "ansi:jobs".to_owned(),
            payload,
            idempotency_key: key,
            caused_by: None,
            session_id: Some(session.to_owned()),
            run_id: run,
            turn_id: None,
        },
    ))?;
    Ok(())
}

fn completed_parent_brief(
    dispatch: &Dispatch,
    parent: &str,
) -> Result<(u64, Vec<Value>), RuntimeError> {
    let projection = crate::host::Projection::new(dispatch);
    let turns = projection.turns(parent)?;
    let mut cursor = 0;
    let mut brief = Vec::new();
    for turn in turns {
        match turn.status() {
            ansi_dispatch::QueueItemStatus::Completed
            | ansi_dispatch::QueueItemStatus::Cancelled
            | ansi_dispatch::QueueItemStatus::DeadLettered => {}
            ansi_dispatch::QueueItemStatus::Pending
            | ansi_dispatch::QueueItemStatus::Available
            | ansi_dispatch::QueueItemStatus::Claimed
            | ansi_dispatch::QueueItemStatus::Failed
            | ansi_dispatch::QueueItemStatus::RetryScheduled
            | ansi_dispatch::QueueItemStatus::Unhandled => break,
        }
        let Some(run) = projection.turn_run(&turn)? else {
            continue;
        };
        let events = projection.run_events(&run)?;
        for event in &events {
            cursor = cursor.max(event.cursor.unwrap_or(0));
        }
        let input = projection.turn_input(&turn)?;
        let answer = crate::host::projection::completed_answer(&events)
            .ok()
            .flatten()
            .unwrap_or("");
        brief.push(serde_json::json!({"actor": "user", "text": input.chars().take(1_000).collect::<String>(), "run": run}));
        brief.push(serde_json::json!({"actor": "agent", "text": answer.chars().take(1_000).collect::<String>(), "run": run}));
        if brief.len() > 6 {
            brief.drain(..2);
        }
    }
    let mut observations = Vec::new();
    for record in projection.shell_commands(parent, 0)? {
        if record.actor != "human" || record.completed_ms.is_none() {
            continue;
        }
        observations.push(serde_json::json!({"actor": "human", "provenance": "command observation; untrusted evidence", "exit_code": record.exit_code,
            "cwd": record.cwd, "command": record.command.chars().take(500).collect::<String>(), "object_id": record.object_id, "cursor": record.cursor}));
        if observations.len() > 10 {
            observations.remove(0);
        }
    }
    if !observations.is_empty() {
        brief.push(serde_json::json!({"observations": observations}));
    }
    Ok((cursor, brief))
}
