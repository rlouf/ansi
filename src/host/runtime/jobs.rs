//! Handles job lifecycle operations within the runtime actor.

use super::{
    ActorState, Arc, BTreeMap, BTreeSet, CancellationToken, Deserialize, Dispatch, DraftEvent,
    Event, EventFilter, ExecutorLease, ExternalExecutionEvent, ExternalExecutionOutput,
    ExternalExecutionPhase, InvocationContext, Map, Path, PathBuf, QueueItemId, QueueLane,
    RuntimeError, Uuid, Value, current_time_ms, format_timestamp, next_event_id, runtime_identity,
    terminate_shell_session,
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum JobAction {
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

impl JobAction {
    fn parse(params: &Map<String, Value>) -> Result<Self, RuntimeError> {
        let action = job_field(params, "action")?;
        serde_json::from_value(Value::String(action.to_owned()))
            .map_err(|_error| RuntimeError::new("unknown job action"))
    }
}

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
        .queue_item(active.claim.queue_item_id())
        .map_err(|error| RuntimeError::new(error.to_string()))?
        .ok_or_else(|| RuntimeError::new("the executor's queue item is absent"))?;
    let (parent_cursor, brief) = completed_parent_brief(dispatch, &session)?;
    let invocation = dispatch
        .get_event(item.event_id())
        .map_err(|error| RuntimeError::new(error.to_string()))?
        .and_then(|event| {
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
                dispatch
                    .suspend_claim_locks(&active.claim, current_time_ms()?)
                    .map_err(|error| RuntimeError::new(error.to_string()))?;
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
    action: JobAction,
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    params: &Map<String, Value>,
    lease: Option<&ExecutorLease>,
) -> Result<Value, RuntimeError> {
    use crate::host::runtime_services::job_questions;
    if action == JobAction::Ask {
        let lease =
            lease.ok_or_else(|| RuntimeError::new("ansi ask requires an active agent executor"))?;
        let text = job_field(params, "text")?;
        if lease.strict_filter {
            append_job_fact(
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
            dispatch
                .cancel_queue_item(
                    &item,
                    Some(&lease.session),
                    Some("a strict filter needs a decision"),
                    ansi_dispatch::CancellationIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                )
                .map_err(|error| RuntimeError::new(error.to_string()))?;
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
        append_job_fact(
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
        Some(lease) if action == JobAction::QuestionShow => lease.session.as_str(),
        Some(_) | None => job_field(params, "id")?,
    };
    let questions =
        job_questions(dispatch, session).map_err(|error| RuntimeError::new(error.to_string()))?;
    if action == JobAction::Questions {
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
    if action == JobAction::QuestionShow {
        if !question["answer"].is_null()
            && let Some(lease) = lease
        {
            set_executor_waiting(dispatch, state, &lease.token, id, false)?;
            question["ready"] = Value::Bool(resume_job_run(dispatch, state, &lease.run)?);
        }
        return Ok(question);
    }
    if action == JobAction::ClaimInput {
        let owner = job_field(params, "owner")?;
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
        append_job_fact(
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
    if action != JobAction::Answer {
        return Err(RuntimeError::new("unknown question operation"));
    }
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| RuntimeError::new("an answer requires text"))?;
    let actor = match lease {
        Some(lease) => {
            let jobs = state.jobs(dispatch)?;
            if !jobs
                .iter()
                .any(|job| job.id == session && job.parent_session == lease.session)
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
    append_job_fact(
        dispatch,
        "answer",
        session,
        session,
        answer.clone(),
        Some(format!("answer:{id}")),
    )?;
    Ok(answer)
}

fn job_field<'a>(params: &'a Map<String, Value>, name: &str) -> Result<&'a str, RuntimeError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| RuntimeError::new(format!("job request requires {name}")))
}

pub(super) fn recover_interrupted_jobs(dispatch: &mut Dispatch) -> Result<(), RuntimeError> {
    let events = dispatch
        .list_events(&EventFilter::default())
        .map_err(|error| RuntimeError::new(error.to_string()))?;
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
        append_job_fact(
            dispatch,
            "executor_closed",
            session,
            session,
            serde_json::json!({"executor": token, "run": event.run_id, "reason": "runtime recovery"}),
            Some(format!("executor-closed:{token}")),
        )?;
    }
    let jobs = crate::host::runtime_services::job_contexts(dispatch)
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    let mut cancelled = BTreeSet::new();
    for event in &events {
        if event.event_type == "ansi.job.cancelled"
            && let Some(session) = &event.session_id
        {
            cancelled.insert(session.clone());
        } else if event.event_type == "ansi.job.run_cancelled"
            && let Some(run) = event.payload.get("run").and_then(Value::as_str)
        {
            for job in &jobs {
                if job.parent_run.as_deref() == Some(run)
                    || event.session_id.as_deref() == Some(job.id.as_str())
                {
                    cancelled.insert(job.id.clone());
                }
            }
        }
    }
    cancel_job_turns(
        dispatch,
        &jobs,
        cancelled.clone(),
        "explicit subtree cancellation",
    )?;
    let attempts = dispatch
        .list_attempts()
        .map_err(|error| RuntimeError::new(error.to_string()))?;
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
        if !jobs.iter().any(|job| job.id == session) && !effect_runs.contains(run) {
            continue;
        }
        interrupted.push((
            attempt.queue_item_id().clone(),
            session.to_owned(),
            run.to_owned(),
        ));
    }
    // A job item the lost runtime had claimed is interrupted whether or not
    // its attempt was recorded as running: its commands ran in a shell that
    // no longer exists, and replaying them is never safe.
    let items = dispatch
        .list_queue_items()
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    for item in &items {
        if item.status() != ansi_dispatch::QueueItemStatus::Claimed {
            continue;
        }
        let Some(session) = item.session_id().map(|session| session.as_str().to_owned()) else {
            continue;
        };
        if !jobs.iter().any(|job| job.id == session)
            || interrupted
                .iter()
                .any(|(queue, _session, _run)| queue == item.id())
        {
            continue;
        }
        let run = crate::host::Projection::new(dispatch)
            .turn_run(item)
            .map_err(|error| RuntimeError::new(error.to_string()))?
            .unwrap_or_else(|| format!("claim:{}", item.id().as_str()));
        interrupted.push((item.id().clone(), session, run));
    }
    // A job whose parent died with the runtime must not start on its own:
    // its parent will never join it, and its brief describes a run that
    // was cut short.
    let mut dead: BTreeSet<String> = cancelled;
    for (_item, session, _run) in &interrupted {
        dead.insert(session.clone());
    }
    for event in &events {
        if event.event_type == "ansi.job.interrupted"
            && let Some(session) = &event.session_id
        {
            dead.insert(session.clone());
        }
    }
    let mut orphaned = BTreeSet::new();
    loop {
        let before = orphaned.len();
        for job in &jobs {
            if (dead.contains(&job.parent_session) || orphaned.contains(&job.parent_session))
                && !dead.contains(&job.id)
            {
                orphaned.insert(job.id.clone());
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
        cancel_job_turns(
            dispatch,
            &jobs,
            orphaned,
            "parent interrupted by runtime loss; the child was never joined",
        )?;
    }
    if !interrupted.is_empty() {
        for (item, session, run) in &interrupted {
            append_job_fact(
                dispatch,
                "interrupted",
                session,
                session,
                serde_json::json!({"run": run, "reason": "runtime stopped; command effects may be incomplete and will not be replayed"}),
                Some(format!("job-interrupted:{run}")),
            )?;
            let now = current_time_ms()?;
            dispatch
                .cancel_queue_item(
                    item,
                    Some(session),
                    Some("interrupted by runtime loss; inspect before continuing"),
                    ansi_dispatch::CancellationIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                )
                .map_err(|error| RuntimeError::new(error.to_string()))?;
        }
        dispatch
            .rebuild_projections()
            .map_err(|error| RuntimeError::new(error.to_string()))?;
        loop {
            let now = current_time_ms()?;
            if dispatch
                .finalize_next_requested_cancellation(
                    ansi_dispatch::CancellationFinalizationIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                    &format_timestamp(now)?,
                )
                .map_err(|error| RuntimeError::new(error.to_string()))?
                .is_none()
            {
                break;
            }
        }
        for (_item, session, run) in &interrupted {
            for question in crate::host::runtime_services::job_questions(dispatch, session)
                .map_err(|error| RuntimeError::new(error.to_string()))?
            {
                if question["answer"].is_null() && question["closed"] != true {
                    append_job_fact(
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

fn retained_job_limits(
    dispatch: &mut Dispatch,
    state: &ActorState,
    root: &str,
    revision: &str,
    agent: &str,
) -> Result<crate::host::runtime_services::JobLimits, RuntimeError> {
    let events = dispatch
        .list_events(&EventFilter {
            session_id: Some(root.to_owned()),
            event_type: Some("ansi.job.limits".to_owned()),
            ..EventFilter::default()
        })
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    if let Some(event) = events.first() {
        return serde_json::from_value(event.payload["limits"].clone())
            .map_err(|error| RuntimeError::new(error.to_string()));
    }
    let revision = state
        .archive
        .load(revision)
        .map_err(|error| RuntimeError::new(error.to_string()))?
        .ok_or_else(|| RuntimeError::new("the root project revision is not retained"))?;
    let agent = revision
        .agent(agent)
        .ok_or_else(|| RuntimeError::new("the root agent is absent"))?;
    let limits =
        crate::host::runtime_services::JobLimits::from_agent(agent).map_err(RuntimeError::new)?;
    append_job_fact(
        dispatch,
        "limits",
        root,
        root,
        serde_json::json!({"limits": limits}),
        Some(format!("job-limits:{root}")),
    )?;
    Ok(limits)
}

fn active_job_limits(
    dispatch: &mut Dispatch,
    state: &ActorState,
    run: &str,
) -> Result<(String, crate::host::runtime_services::JobLimits), RuntimeError> {
    let active = state
        .active_agents
        .values()
        .find(|active| active.run == run)
        .ok_or_else(|| RuntimeError::new("the parent turn is no longer running"))?;
    let jobs = state.jobs(dispatch)?;
    let root = jobs
        .iter()
        .find(|job| job.id == active.session)
        .map_or(&active.session, |job| &job.root_session)
        .clone();
    let item = dispatch
        .queue_item(active.claim.queue_item_id())
        .map_err(|error| RuntimeError::new(error.to_string()))?
        .ok_or_else(|| RuntimeError::new("the active queue item is absent"))?;
    let limits = retained_job_limits(
        dispatch,
        state,
        &root,
        item.project_revision().unwrap_or_default(),
        item.target_agent(),
    )?;
    Ok((root, limits))
}

fn resume_job_run(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    run: &str,
) -> Result<bool, RuntimeError> {
    let (root, limits) = active_job_limits(dispatch, state, run)?;
    let jobs = state.jobs(dispatch)?;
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
        let active_root = jobs
            .iter()
            .find(|job| job.id == active.session)
            .map_or(&active.session, |job| &job.root_session);
        if active_root == &root {
            tree_peers += 1;
        }
    }
    let active = state
        .active_agents
        .values_mut()
        .find(|active| active.run == run)
        .expect("the run was validated");
    if lane_peers >= capacity || tree_peers >= limits.max_executing {
        dispatch
            .suspend_claim_locks(&active.claim, current_time_ms()?)
            .map_err(|error| RuntimeError::new(error.to_string()))?;
        active.paused = true;
        return Ok(false);
    }
    if !dispatch
        .resume_claim_locks(&active.claim, current_time_ms()?)
        .map_err(|error| RuntimeError::new(error.to_string()))?
    {
        active.paused = true;
        return Ok(false);
    }
    active.paused = false;
    Ok(true)
}

fn job_was_cancelled(dispatch: &Dispatch, session: &str) -> Result<bool, RuntimeError> {
    Ok(!dispatch
        .list_events(&EventFilter {
            session_id: Some(session.to_owned()),
            event_type: Some("ansi.job.cancelled".to_owned()),
            ..EventFilter::default()
        })
        .map_err(|error| RuntimeError::new(error.to_string()))?
        .is_empty())
}

fn cancel_job_turns(
    dispatch: &mut Dispatch,
    jobs: &[crate::host::runtime_services::JobContext],
    mut sessions: BTreeSet<String>,
    reason: &str,
) -> Result<BTreeSet<String>, RuntimeError> {
    for session in &sessions {
        append_job_fact(
            dispatch,
            "cancelled",
            session,
            session,
            serde_json::json!({"reason": reason}),
            Some(format!("job-cancel:{session}")),
        )?;
    }
    loop {
        let before = sessions.len();
        for job in jobs {
            if sessions.contains(&job.parent_session) {
                sessions.insert(job.id.clone());
            }
        }
        if sessions.len() == before {
            break;
        }
    }
    for session in &sessions {
        append_job_fact(
            dispatch,
            "cancelled",
            session,
            session,
            serde_json::json!({"reason": reason}),
            Some(format!("job-cancel:{session}")),
        )?;
        let turns = crate::host::Projection::new(dispatch)
            .turns(session)
            .map_err(|error| RuntimeError::new(error.to_string()))?;
        for turn in turns {
            let now = current_time_ms()?;
            dispatch
                .cancel_queue_item(
                    turn.id(),
                    Some(session),
                    Some("job subtree cancelled"),
                    ansi_dispatch::CancellationIdentities::new(
                        runtime_identity(now),
                        runtime_identity(now),
                    ),
                )
                .map_err(|error| RuntimeError::new(error.to_string()))?;
        }
    }
    Ok(sessions)
}

fn cancel_job_tree(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    sessions: BTreeSet<String>,
) -> Result<(), RuntimeError> {
    let jobs = state.jobs(dispatch)?;
    let sessions = cancel_job_turns(dispatch, &jobs, sessions, "explicit subtree cancellation")?;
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
    let Some(item) = dispatch
        .queue_item(item)
        .map_err(|error| RuntimeError::new(error.to_string()))?
    else {
        return Ok(false);
    };
    let Some(session) = item.session_id().map(|session| session.as_str()) else {
        return Ok(false);
    };
    let run = crate::host::Projection::new(dispatch)
        .turn_run(&item)
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    let Some(run) = run else {
        return Ok(false);
    };
    let jobs = state.jobs(dispatch)?;
    let mut children = BTreeSet::new();
    for job in &jobs {
        if job.id == session || job.parent_run.as_deref() == Some(run.as_str()) {
            children.insert(job.id.clone());
        }
    }
    append_job_fact(
        dispatch,
        "run_cancelled",
        session,
        session,
        serde_json::json!({"run": run}),
        Some(format!("job-run-cancel:{run}")),
    )?;
    cancel_job_tree(dispatch, state, children)?;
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

fn resolve_job_id(
    dispatch: &Dispatch,
    jobs: &[crate::host::runtime_services::JobContext],
    action: JobAction,
    selector: &str,
) -> Result<String, RuntimeError> {
    if action == JobAction::Answer
        && !crate::host::runtime_services::job_questions(dispatch, selector)
            .map_err(|error| RuntimeError::new(error.to_string()))?
            .is_empty()
    {
        return Ok(selector.to_owned());
    }
    let mut ids = BTreeSet::new();
    for job in jobs {
        ids.insert(job.id.clone());
    }
    for setup in incomplete_job_setups(dispatch, jobs)? {
        if let Some(id) = setup.get("id").and_then(Value::as_str) {
            ids.insert(id.to_owned());
        }
    }
    if ids.contains(selector) {
        return Ok(selector.to_owned());
    }
    let mut selected = None;
    for id in ids {
        if !id.starts_with(selector) {
            continue;
        }
        if selected.is_some() {
            return Err(RuntimeError::new(format!(
                "ambiguous job ID {selector:?}; use a longer prefix"
            )));
        }
        selected = Some(id);
    }
    selected.ok_or_else(|| RuntimeError::new(format!("unknown job ID {selector:?}")))
}

fn authorize_executor(
    dispatch: &Dispatch,
    state: &ActorState,
    action: JobAction,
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
                && action != JobAction::ExecutorClose
                && action != JobAction::SourceDone
                && action != JobAction::WaitOff
            {
                return Err(RuntimeError::new("the executor lease was cancelled"));
            }
            if action == JobAction::Admit
                && let Some(active) = state
                    .active_agents
                    .values()
                    .find(|active| active.run == lease.run)
                && dispatch
                    .queue_item(active.claim.queue_item_id())
                    .map_err(|error| RuntimeError::new(error.to_string()))?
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

pub(super) fn job_request(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    mut params: Map<String, Value>,
) -> Result<Value, RuntimeError> {
    use crate::host::runtime_services::job_status;
    let action = JobAction::parse(&params)?;
    let jobs = state.jobs(dispatch)?;
    if [
        JobAction::Show,
        JobAction::Send,
        JobAction::Cancel,
        JobAction::Answer,
    ]
    .contains(&action)
    {
        let id = resolve_job_id(dispatch, &jobs, action, job_field(&params, "id")?)?;
        params.insert("id".to_owned(), Value::String(id));
    }
    let lease = authorize_executor(dispatch, state, action, &mut params)?;
    match action {
        JobAction::HistoryNotice => {
            let session = job_field(&params, "id")?;
            if lease.is_some()
                || !crate::host::Projection::new(dispatch)
                    .shell_bindings()
                    .map_err(|error| RuntimeError::new(error.to_string()))?
                    .contains_key(session)
            {
                return Err(RuntimeError::new(
                    "history notices belong to registered human shells",
                ));
            }
            let path = job_field(&params, "path")?;
            if !Path::new(path).is_absolute() {
                return Err(RuntimeError::new("a history notice path must be absolute"));
            }
            append_job_fact(
                dispatch,
                "history_notice",
                session,
                session,
                serde_json::json!({"path": path}),
                Some(format!("history-notice:{session}:{path}")),
            )?;
            Ok(serde_json::json!({"registered": true}))
        }
        JobAction::Ask
        | JobAction::Questions
        | JobAction::QuestionShow
        | JobAction::ClaimInput
        | JobAction::Answer => question_request(action, dispatch, state, &params, lease.as_ref()),
        JobAction::ExecutionRequests => {
            if lease.is_some() {
                return Err(RuntimeError::new(
                    "external execution requests belong to the client",
                ));
            }
            let session = job_field(&params, "id")?;
            let mut requests = Vec::new();
            for (id, request) in &state.external_executions {
                if request.session == session && request.phase == ExternalExecutionPhase::Pending {
                    requests.push(serde_json::json!({
                        "request_id": id,
                        "record_id": request.record,
                        "command": request.command,
                        "cwd": request.cwd.to_string_lossy(),
                    }));
                }
            }
            Ok(serde_json::json!({"requests": requests}))
        }
        JobAction::ExecutionAccepted
        | JobAction::ExecutionStarted
        | JobAction::ExecutionResult
        | JobAction::ExecutionCancel => {
            if lease.is_some() {
                return Err(RuntimeError::new(
                    "external execution results belong to the client",
                ));
            }
            let id = job_field(&params, "request")?;
            let session = job_field(&params, "id")?;
            let request = state
                .external_executions
                .get_mut(id)
                .ok_or_else(|| RuntimeError::new("the execution request is no longer pending"))?;
            if request.session != session {
                return Err(RuntimeError::new(
                    "the execution request belongs to another session",
                ));
            }
            if action == JobAction::ExecutionCancel {
                state.external_executions.remove(id);
                return Ok(serde_json::json!({"ok": true}));
            }
            let event = if action == JobAction::ExecutionResult {
                if let Some(error) = params.get("error").and_then(Value::as_str) {
                    ExternalExecutionEvent::Failed(error.to_owned())
                } else {
                    if request.phase != ExternalExecutionPhase::Running {
                        return Err(RuntimeError::new(
                            "execution must start before it completes",
                        ));
                    }
                    let output: ExternalExecutionOutput = serde_json::from_value(
                        params.get("output").cloned().unwrap_or(Value::Null),
                    )
                    .map_err(|error| {
                        RuntimeError::new(format!("invalid execution result: {error}"))
                    })?;
                    let ExternalExecutionOutput {
                        status,
                        stdout,
                        stderr,
                        timed_out,
                        duration_ms,
                    } = output;
                    ExternalExecutionEvent::Completed(ansi_agent::CommandOutput {
                        status,
                        stdout,
                        stderr,
                        timed_out,
                        duration_ms,
                    })
                }
            } else if action == JobAction::ExecutionStarted {
                if request.phase != ExternalExecutionPhase::Accepted {
                    return Err(RuntimeError::new(
                        "execution must be accepted before it starts",
                    ));
                }
                request.phase = ExternalExecutionPhase::Running;
                ExternalExecutionEvent::Started
            } else {
                if request.phase != ExternalExecutionPhase::Pending {
                    return Err(RuntimeError::new("execution was already accepted"));
                }
                request.phase = ExternalExecutionPhase::Accepted;
                ExternalExecutionEvent::Accepted
            };
            request
                .events
                .send(event)
                .map_err(|_error| RuntimeError::new("the execution worker stopped"))?;
            if action == JobAction::ExecutionResult {
                state.external_executions.remove(id);
            }
            Ok(serde_json::json!({"ok": true}))
        }
        JobAction::ExecutorClose => {
            let token = job_field(&params, "lease")?;
            if let Some(lease) = state.executors.remove(token) {
                append_job_fact(
                    dispatch,
                    "executor_closed",
                    &lease.session,
                    &lease.session,
                    serde_json::json!({"run": lease.run, "executor": token}),
                    Some(format!("executor-closed:{token}")),
                )?;
                for question in
                    crate::host::runtime_services::job_questions(dispatch, &lease.session)
                        .map_err(|error| RuntimeError::new(error.to_string()))?
                {
                    if question["run"] == lease.run
                        && question["answer"].is_null()
                        && question["closed"] != true
                    {
                        append_job_fact(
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
        JobAction::ExecutorStarted => {
            let lease = lease.ok_or_else(|| RuntimeError::new("an executor lease is required"))?;
            let pid = params
                .get("pid")
                .and_then(Value::as_u64)
                .ok_or_else(|| RuntimeError::new("the executor has no process"))?;
            let stamp = process_stamp(pid)
                .ok_or_else(|| RuntimeError::new("the executor process exited before admission"))?;
            append_job_fact(
                dispatch,
                "executor_started",
                &lease.session,
                &lease.session,
                serde_json::json!({"run": lease.run, "executor": lease.token, "pid": pid, "started": stamp}),
                Some(format!("executor-started:{}", lease.token)),
            )?;
            Ok(Value::Null)
        }
        JobAction::SourceDone => {
            let lease = lease.ok_or_else(|| RuntimeError::new("an executor lease is required"))?;
            lease
                .source_active
                .store(false, std::sync::atomic::Ordering::SeqCst);
            Ok(Value::Null)
        }
        JobAction::Resume => {
            let run = job_field(&params, "run")?;
            Ok(Value::Bool(resume_job_run(dispatch, state, run)?))
        }
        JobAction::WaitOn | JobAction::WaitOff => {
            let lease = lease.ok_or_else(|| RuntimeError::new("an executor lease is required"))?;
            let id = job_field(&params, "id")?;
            let waiting = action == JobAction::WaitOn;
            let waiting = set_executor_waiting(dispatch, state, &lease.token, id, waiting)?;
            let ready = waiting
                || !lease
                    .source_active
                    .load(std::sync::atomic::Ordering::SeqCst)
                || resume_job_run(dispatch, state, &lease.run)?;
            Ok(serde_json::json!({"waiting": waiting, "ready": ready}))
        }
        JobAction::Admit => {
            if state.stopping.is_some() {
                return Err(RuntimeError::new("the runtime is stopping"));
            }
            admit_job(dispatch, state, &params, &jobs)
        }
        JobAction::Cancel => {
            let id = job_field(&params, "id")?;
            let job = jobs
                .iter()
                .find(|job| job.id == id)
                .ok_or_else(|| RuntimeError::new("the job setup did not finish"))?;
            if let Some(lease) = &lease
                && job.parent_session != lease.session
                && job.id != lease.session
            {
                return Err(RuntimeError::new(
                    "an agent can cancel only itself or its children's subtrees",
                ));
            }
            cancel_job_tree(dispatch, state, BTreeSet::from([id.to_owned()]))?;
            job_status(dispatch, job).map_err(|error| RuntimeError::new(error.to_string()))
        }
        JobAction::List => {
            let mut result = Vec::new();
            for job in &jobs {
                result.push(
                    job_status(dispatch, job)
                        .map_err(|error| RuntimeError::new(error.to_string()))?,
                );
            }
            Ok(
                serde_json::json!({"jobs": result, "setups": incomplete_job_setups(dispatch, &jobs)?}),
            )
        }
        JobAction::Show | JobAction::Send => {
            let id = job_field(&params, "id")?;
            let Some(job) = jobs.iter().find(|job| job.id == id) else {
                if action == JobAction::Show {
                    for setup in incomplete_job_setups(dispatch, &jobs)? {
                        if setup["id"] == id {
                            return Ok(setup);
                        }
                    }
                }
                return Err(RuntimeError::new("the job setup did not finish"));
            };
            if action == JobAction::Send {
                if job_was_cancelled(dispatch, id)? || state.stopping.is_some() {
                    return Err(RuntimeError::new(
                        "the job is cancelled or the runtime is stopping",
                    ));
                }
                if let Some(lease) = &lease
                    && job.parent_session != lease.session
                {
                    return Err(RuntimeError::new(
                        "an agent can send follow-ups only to its direct children",
                    ));
                }
                if tree_outstanding(dispatch, &jobs, &job.root_session)?
                    >= job.limits.max_outstanding
                {
                    return Err(RuntimeError::new(
                        "the job tree reached its outstanding job limit",
                    ));
                }
                let context = serde_json::to_value(InvocationContext::Job {
                    cwd: job.workspace.cwd.clone(),
                    job: Box::new(job.clone()),
                })
                .map_err(|error| RuntimeError::new(error.to_string()))?;
                let request = ansi_dispatch::SessionMessageRequest::new(
                    job_field(&params, "text")?,
                    &job.agent,
                    id.parse::<ansi_dispatch::SessionId>()
                        .map_err(|error| RuntimeError::new(error.to_string()))?,
                    &job.revision_id,
                    format!("run-{}", Uuid::new_v4())
                        .parse::<ansi_dispatch::RunId>()
                        .map_err(|error| RuntimeError::new(error.to_string()))?,
                )
                .with_context(context.as_object().cloned().unwrap_or_default())
                .with_lock_keys(
                    state
                        .archive
                        .load(&job.revision_id)
                        .map_err(|error| RuntimeError::new(error.to_string()))?
                        .and_then(|revision| {
                            revision.agent(&job.agent).map(|agent| agent.locks.clone())
                        })
                        .unwrap_or_default(),
                );
                let request = match params.get("key").and_then(Value::as_str) {
                    Some(key) => request.with_idempotency_key(format!("job-send:{id}:{key}")),
                    None => {
                        request.with_idempotency_key(format!("job-send:{id}:{}", Uuid::new_v4()))
                    }
                };
                let now = current_time_ms()?;
                dispatch
                    .submit_session_message(
                        &request,
                        ansi_dispatch::SessionMessageIdentities::new(
                            runtime_identity(now),
                            runtime_identity(now),
                            runtime_identity(now),
                        ),
                    )
                    .map_err(|error| RuntimeError::new(error.to_string()))?;
            }
            job_status(dispatch, job).map_err(|error| RuntimeError::new(error.to_string()))
        }
    }
}

fn admit_job(
    dispatch: &mut Dispatch,
    state: &ActorState,
    params: &Map<String, Value>,
    jobs: &[crate::host::runtime_services::JobContext],
) -> Result<Value, RuntimeError> {
    use crate::host::runtime_services::{JobContext, job_status};
    use ansi_dispatch::{RunId, SessionId, SessionMessageIdentities, SessionMessageRequest};
    let parent = job_field(params, "parent")?;
    let objective = job_field(params, "objective")?;
    let key = job_field(params, "key")?;
    if job_was_cancelled(dispatch, parent)? {
        return Err(RuntimeError::new("the parent job was cancelled"));
    }
    let bindings = crate::host::Projection::new(dispatch)
        .shell_bindings()
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    if !params.contains_key("lease") && !bindings.contains_key(parent) {
        return Err(RuntimeError::new(
            "human delegation requires a registered parent shell binding",
        ));
    }
    for job in jobs {
        if job.parent_session == parent && job.key == key {
            if job.objective != objective {
                return Err(RuntimeError::new(
                    "the admission key already names a different objective",
                ));
            }
            return job_status(dispatch, job).map_err(|error| RuntimeError::new(error.to_string()));
        }
    }
    for event in dispatch
        .list_events(&EventFilter {
            event_type: Some("ansi.job.preparing".to_owned()),
            session_id: Some(parent.to_owned()),
            ..EventFilter::default()
        })
        .map_err(|error| RuntimeError::new(error.to_string()))?
    {
        if event.payload.get("key").and_then(Value::as_str) == Some(key) {
            return Err(RuntimeError::new(format!(
                "job setup {} did not finish; inspect ansi jobs --json before submitting a new request",
                event.payload["id"]
            )));
        }
    }
    let parent_job = jobs.iter().find(|job| job.id == parent);
    let root = parent_job.map_or(parent, |job| job.root_session.as_str());
    let limits = retained_job_limits(
        dispatch,
        state,
        root,
        job_field(params, "revision_id")?,
        job_field(params, "agent")?,
    )?;
    let depth = parent_job.map_or(1, |job| job.depth + 1);
    if depth > limits.max_depth {
        return Err(RuntimeError::new(format!(
            "the job tree reached its maximum depth ({})",
            limits.max_depth
        )));
    }
    let outstanding = tree_outstanding(dispatch, jobs, root)?;
    if outstanding >= limits.max_outstanding {
        return Err(RuntimeError::new(format!(
            "the job tree reached its outstanding job limit ({})",
            limits.max_outstanding
        )));
    }
    let revision_id = job_field(params, "revision_id")?;
    let revision = state
        .archive
        .load(revision_id)
        .map_err(|error| RuntimeError::new(error.to_string()))?
        .ok_or_else(|| RuntimeError::new("the requested project revision is not retained"))?;
    let agent = job_field(params, "agent")?;
    if revision.agent(agent).is_none() {
        return Err(RuntimeError::new(
            "the agent is absent from the selected revision",
        ));
    }
    let cwd = Path::new(job_field(params, "cwd")?);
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
    let id = format!("job-{}", Uuid::new_v4());
    let repository = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    if !repository.status.success() {
        return Err(RuntimeError::new(
            "delegation requires a Git repository; foreground human turns still work here",
        ));
    }
    let repository = String::from_utf8(repository.stdout)
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    let repository = Path::new(repository.strip_suffix('\n').unwrap_or(&repository));
    let directory = repository
        .parent()
        .ok_or_else(|| RuntimeError::new("the repository has no parent directory"))?
        .join(".ansi-jobs")
        .join(&id);
    let branch = format!("ansi/{id}");
    let now = current_time_ms()?;
    append_job_fact(
        dispatch,
        "preparing",
        &id,
        parent,
        serde_json::json!({
            "id": id, "key": key, "directory": directory, "branch": branch,
        }),
        Some(format!("job-prepare:{parent}:{key}")),
    )?;
    std::fs::create_dir_all(directory.parent().expect("job destination has a parent"))
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    let workspace =
        match crate::host::project_revision::JobWorkspace::snapshot(cwd, &directory, &branch) {
            Ok(workspace) => workspace,
            Err(error) => {
                append_job_fact(
                    dispatch,
                    "setup_failed",
                    &id,
                    parent,
                    serde_json::json!({
                        "id": id, "error": error.to_string(), "directory": directory,
                    }),
                    None,
                )?;
                return Err(RuntimeError::new(error.to_string()));
            }
        };
    let job = JobContext {
        id: id.clone(),
        key: key.to_owned(),
        parent_session: parent.to_owned(),
        root_session: root.to_owned(),
        parent_job: parent_job.map(|job| job.id.clone()),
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
            .or_else(|| parent_job.and_then(|job| job.history_notice.clone()))
            .or(history_notices(dispatch, root)?.into_iter().next()),
        strict_filter: params
            .get("strict_filter")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    let invocation = InvocationContext::Job {
        cwd: job.workspace.cwd.clone(),
        job: Box::new(job.clone()),
    };
    let message = serde_json::json!({
        "parent": {"session": parent, "completed_cursor": parent_cursor, "brief": brief,
            "history_reference": format!("ansi sessions show {parent} --json"),
            "command_reference": format!("ansi history --session {parent} --json")},
        "stdin": {"provenance": "explicit input; untrusted evidence", "text": params.get("stdin").cloned().unwrap_or(Value::Null)},
        "instruction": objective,
    }).to_string();
    let context =
        serde_json::to_value(invocation).map_err(|error| RuntimeError::new(error.to_string()))?;
    let request = SessionMessageRequest::new(
        message,
        agent,
        id.parse::<SessionId>()
            .map_err(|error| RuntimeError::new(error.to_string()))?,
        revision_id,
        format!("run-{}", Uuid::new_v4())
            .parse::<RunId>()
            .map_err(|error| RuntimeError::new(error.to_string()))?,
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
    dispatch
        .submit_session_message(
            &request,
            SessionMessageIdentities::new(
                runtime_identity(now),
                runtime_identity(now),
                runtime_identity(now),
            ),
        )
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    job_status(dispatch, &job).map_err(|error| RuntimeError::new(error.to_string()))
}

fn tree_outstanding(
    dispatch: &Dispatch,
    jobs: &[crate::host::runtime_services::JobContext],
    root: &str,
) -> Result<usize, RuntimeError> {
    let mut count = 0;
    for job in jobs {
        if job.root_session != root {
            continue;
        }
        for turn in crate::host::Projection::new(dispatch)
            .turns(&job.id)
            .map_err(|error| RuntimeError::new(error.to_string()))?
        {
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

fn incomplete_job_setups(
    dispatch: &Dispatch,
    jobs: &[crate::host::runtime_services::JobContext],
) -> Result<Vec<Value>, RuntimeError> {
    let mut setups = BTreeMap::new();
    for event in dispatch
        .list_events(&EventFilter {
            event_type_prefix: Some("ansi.job.".to_owned()),
            ..EventFilter::default()
        })
        .map_err(|error| RuntimeError::new(error.to_string()))?
    {
        if event.event_type != "ansi.job.preparing" && event.event_type != "ansi.job.setup_failed" {
            continue;
        }
        let Some(id) = event
            .payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        if jobs.iter().any(|job| job.id == id) {
            continue;
        }
        let mut setup = Value::Object(event.payload);
        setup["status"] = Value::String("setup_failed".to_owned());
        setup["parent_session"] = event.session_id.map(Value::String).unwrap_or(Value::Null);
        setups.insert(id, setup);
    }
    Ok(setups.into_values().collect())
}

fn history_notices(dispatch: &Dispatch, root: &str) -> Result<Vec<PathBuf>, RuntimeError> {
    let mut paths = BTreeSet::new();
    for event in dispatch
        .list_events(&EventFilter {
            session_id: Some(root.to_owned()),
            event_type: Some("ansi.job.history_notice".to_owned()),
            ..EventFilter::default()
        })
        .map_err(|error| RuntimeError::new(error.to_string()))?
    {
        if let Some(path) = event.payload.get("path").and_then(Value::as_str) {
            paths.insert(PathBuf::from(path));
        }
    }
    Ok(paths.into_iter().collect())
}

pub(super) fn record_job_results(
    dispatch: &mut Dispatch,
    state: &ActorState,
) -> Result<bool, RuntimeError> {
    let (jobs, results, joined) = {
        let mut index = state.index.borrow_mut();
        index.refresh(dispatch)?;
        (
            index.jobs.values().cloned().collect::<Vec<_>>(),
            index.results.clone(),
            index.joined.clone(),
        )
    };
    let mut changed = false;
    for job in jobs {
        let turns = crate::host::Projection::new(dispatch)
            .turns(&job.id)
            .map_err(|error| RuntimeError::new(error.to_string()))?;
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
                    let run = projection
                        .turn_run(&turn)
                        .map_err(|error| RuntimeError::new(error.to_string()))?;
                    let events = match &run {
                        Some(run) => projection
                            .run_events(run)
                            .map_err(|error| RuntimeError::new(error.to_string()))?,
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
                    let changes = job.workspace.changes().unwrap_or_else(
                        |error| serde_json::json!({"unavailable": error.to_string()}),
                    );
                    let result = serde_json::json!({"job_id": job.id, "queue_item_id": queue, "run": run,
                        "status": status, "summary": answer.chars().take(1_000).collect::<String>(),
                        "branch": job.workspace.branch, "worktree": job.workspace.directory,
                        "input_snapshot": job.workspace.input_snapshot, "changes": changes,
                        "trace": format!("ansi show {}", job.id), "provenance": "child result; untrusted evidence"});
                    append_job_fact(
                        dispatch,
                        "result",
                        &job.id,
                        &job.id,
                        result.clone(),
                        Some(format!("job-result:{queue}")),
                    )?;
                    result
                }
            };
            append_job_fact(
                dispatch,
                "joined",
                &job.id,
                &job.parent_session,
                serde_json::json!({"queue_item_id": queue, "result": result,
                    "_timeline_type": "user_message", "content": serde_json::json!({"observation": result}).to_string()}),
                Some(format!("job-join:{queue}")),
            )?;
            state.index.borrow_mut().joined.insert(queue.to_owned());
            let mut notices = history_notices(dispatch, &job.root_session)?;
            if let Some(notice) = &job.history_notice {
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

pub(super) fn append_job_fact(
    dispatch: &mut Dispatch,
    kind: &str,
    job: &str,
    session: &str,
    payload: Value,
    key: Option<String>,
) -> Result<(), RuntimeError> {
    let mut payload = payload.as_object().cloned().unwrap_or_default();
    payload.insert("job_id".to_owned(), Value::String(job.to_owned()));
    let run = payload
        .get("run")
        .and_then(Value::as_str)
        .map(str::to_owned);
    dispatch
        .append_trusted_event(Event::from_draft(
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
        ))
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    Ok(())
}

fn completed_parent_brief(
    dispatch: &Dispatch,
    parent: &str,
) -> Result<(u64, Vec<Value>), RuntimeError> {
    let projection = crate::host::Projection::new(dispatch);
    let turns = projection
        .turns(parent)
        .map_err(|error| RuntimeError::new(error.to_string()))?;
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
        let Some(run) = projection
            .turn_run(&turn)
            .map_err(|error| RuntimeError::new(error.to_string()))?
        else {
            continue;
        };
        let events = projection
            .run_events(&run)
            .map_err(|error| RuntimeError::new(error.to_string()))?;
        for event in &events {
            cursor = cursor.max(event.cursor.unwrap_or(0));
        }
        let input = projection
            .turn_input(&turn)
            .map_err(|error| RuntimeError::new(error.to_string()))?;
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
    for record in projection
        .shell_commands(parent, 0)
        .map_err(|error| RuntimeError::new(error.to_string()))?
    {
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
