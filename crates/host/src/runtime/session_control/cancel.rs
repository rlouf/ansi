//! Cancelling a turn and the subtree of children it started.
use super::*;

pub(super) fn cancel_child_turns(
    dispatch: &mut Dispatch,
    children: &[crate::runtime_services::Delegation],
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
    // A subtree that is cancelled stops waiting too: a session parked on a
    // wait would otherwise resume later, into a tree that was told to stop.
    if !children.is_empty() {
        for wait in dispatch.list_active_waits()? {
            if !sessions.contains(wait.session_id().as_str()) {
                continue;
            }
            dispatch.cancel_resource(
                wait.handle(),
                Some("job subtree cancelled"),
                None,
                None,
                runtime_identity(current_time_ms()?),
            )?;
        }
        // It stops listening as well: a session that is continued later
        // does not inherit watches from a tree that was told to stop.
        for session in &sessions {
            let Ok(id) = session.parse::<ansi_dispatch::SessionId>() else {
                continue;
            };
            for watch in dispatch.list_watches(&id)? {
                dispatch.remove_watch(
                    watch.handle(),
                    "job subtree cancelled",
                    &runtime_identity(current_time_ms()?),
                )?;
            }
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
        let turns = crate::Projection::new(dispatch).turns(session)?;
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

pub(super) fn cancel_child_tree(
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
    Ok(())
}

pub(in crate::runtime) fn cancel_turn_tree(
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
    let run = crate::Projection::new(dispatch).turn_run(&item)?;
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
    Ok(true)
}
