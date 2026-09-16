//! Executor leases: the shells a child turn runs its commands through, who
//! may open one, and when a lease is waiting or its owner is gone.
use super::*;

#[cfg(test)]
pub(in crate::host::runtime) fn open_executor(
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

pub(super) fn set_executor_waiting(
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

pub(super) fn process_stamp(pid: u64) -> Option<String> {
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

pub(super) fn input_owner_alive(owner: &Value) -> bool {
    owner
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(process_stamp)
        .is_some_and(|stamp| owner.get("started").and_then(Value::as_str) == Some(stamp.as_str()))
}

pub(super) fn authorize_executor(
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
