//! What a restarted runtime does with what the previous one left behind:
//! children with claimed work are interrupted, their runs resumed, their
//! cancellations finished; and in every session, a tool call or an agent
//! command without a result is closed, so nothing waits on a runtime that
//! is gone and nothing is re-run.
use super::*;
use crate::Projection;
use crate::projection::{TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT, TOOL_STARTED_EVENT};
use crate::session_facts::shell_command_event;
use crate::timeline::SHELL_COMMAND_EVENT;

pub(in crate::runtime) fn recover_interrupted_children(
    dispatch: &mut Dispatch,
) -> Result<(), RuntimeError> {
    let events = dispatch.list_events(&EventFilter::default())?;
    let children = crate::runtime_services::delegations(dispatch)?;
    recover_session_cancellations(dispatch, &children, &events)?;
    let attempts = dispatch.list_attempts()?;
    let mut interrupted = Vec::new();
    let mut dead = BTreeSet::new();
    for attempt in attempts {
        if attempt.status() != ansi_dispatch::AttemptStatus::Running {
            continue;
        }
        let Some(session) = attempt.session_id().map(|session| session.as_str()) else {
            continue;
        };
        dead.insert(session.to_owned());
        let Some(run) = attempt.run_id().map(|run| run.as_str()) else {
            continue;
        };
        if !children.iter().any(|child| child.session_id == session) {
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
        dead.insert(session.clone());
        if !children.iter().any(|child| child.session_id == session)
            || interrupted
                .iter()
                .any(|(queue, _session, _run)| queue == item.id())
        {
            continue;
        }
        let run = crate::Projection::new(dispatch)
            .turn_run(item)?
            .unwrap_or_else(|| format!("claim:{}", item.id().as_str()));
        interrupted.push((item.id().clone(), session, run));
    }
    // A child whose parent died with the runtime must not start on its own:
    // its parent will never join it, and its brief describes a run that
    // was cut short.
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
    // A child parked on a wait has no item in the queue, but would resume
    // later for a parent that is gone. Its wait is cancelled with its turns,
    // and it is then joined as interrupted.
    let parked: BTreeSet<String> = dispatch
        .list_active_waits()?
        .iter()
        .map(|wait| wait.session_id().as_str().to_owned())
        .collect();
    orphaned.retain(|session| {
        parked.contains(session)
            || items.iter().any(|item| {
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
    for session in orphaned.iter().filter(|session| parked.contains(*session)) {
        let last = items
            .iter()
            .rfind(|item| item.session_id().map(|id| id.as_str()) == Some(session.as_str()));
        let Some(run) = last
            .map(|item| crate::Projection::new(dispatch).turn_run(item))
            .transpose()?
            .flatten()
        else {
            continue;
        };
        append_child_fact(
            dispatch,
            "interrupted",
            session,
            session,
            serde_json::json!({"run": run, "reason": "parent interrupted by runtime loss while this session was parked"}),
            Some(format!("job-interrupted:{run}")),
        )?;
    }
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
    }
    Ok(())
}

pub(super) fn recover_session_cancellations(
    dispatch: &mut Dispatch,
    delegations: &[crate::runtime_services::Delegation],
    events: &[Event],
) -> Result<(), RuntimeError> {
    for event in events {
        if event.event_type != crate::event_types::JOB_CANCELLED
            && event.event_type != crate::event_types::JOB_RUN_CANCELLED
        {
            continue;
        }
        let Some(session) = &event.session_id else {
            continue;
        };
        let Some(cutoff) = event.cursor else { continue };
        let mut sessions = BTreeSet::new();
        if event.event_type == crate::event_types::JOB_CANCELLED {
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
            let turns = crate::Projection::new(dispatch).turns(&session)?;
            for turn in turns {
                let request = dispatch.get_event(turn.event_id())?;
                if request.is_none_or(|request| request.cursor.is_none_or(|cursor| cursor > cutoff))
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

/// Closes what the lost runtime left without a result in every session:
/// the tool calls it started and the agent commands it ran. Only the
/// sessions with something open are visited, found by three reads of the
/// journal by event type.
pub(in crate::runtime) fn recover_open_calls(dispatch: &mut Dispatch) -> Result<(), RuntimeError> {
    let by_type = |dispatch: &Dispatch, event_type: &str| {
        dispatch.list_events(&EventFilter {
            event_type: Some(event_type.to_owned()),
            ..EventFilter::default()
        })
    };
    let mut closed = BTreeSet::new();
    for event_type in [TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT] {
        for event in by_type(dispatch, event_type)? {
            if let Some(id) = event.payload.get("tool_call_id").and_then(Value::as_str) {
                closed.insert(id.to_owned());
            }
        }
    }
    let mut sessions = BTreeSet::new();
    for event in by_type(dispatch, TOOL_STARTED_EVENT)? {
        let open = event
            .payload
            .get("tool_call_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !closed.contains(id));
        if open && let Some(session) = event.session_id {
            sessions.insert(session);
        }
    }
    for event in by_type(dispatch, SHELL_COMMAND_EVENT)? {
        if event.payload.get("actor").and_then(Value::as_str) == Some("agent")
            && let Some(session) = event.session_id
        {
            sessions.insert(session);
        }
    }
    for session in sessions {
        recover_open_calls_in(dispatch, &session)?;
    }
    Ok(())
}

/// Finishes what the lost runtime left open in `session`, when nothing runs
/// in it: an agent command without an outcome is recorded as unknown, and a
/// tool call without a result as interrupted, so the model sees it on the
/// next turn. Nothing is re-run.
fn recover_open_calls_in(dispatch: &mut Dispatch, session: &str) -> Result<(), RuntimeError> {
    let running = session
        .parse::<ansi_dispatch::SessionId>()
        .ok()
        .and_then(|id| dispatch.session_status(&id).ok())
        .is_some_and(|status| status.active_run_id().is_some());
    if running {
        return Ok(());
    }
    let (started, records) = {
        let projection = Projection::new(dispatch);
        let mut started: BTreeMap<String, Event> = BTreeMap::new();
        for event in projection.session_events(session)? {
            let Some(call_id) = event.payload.get("tool_call_id").and_then(Value::as_str) else {
                continue;
            };
            if event.event_type == TOOL_STARTED_EVENT {
                started.insert(call_id.to_owned(), event.clone());
            }
            if event.event_type == TOOL_COMPLETED_EVENT || event.event_type == TOOL_FAILED_EVENT {
                started.remove(call_id);
            }
        }
        (started, projection.shell_commands(session, 0)?)
    };
    let now = current_time_ms()?;
    for mut record in records {
        if record.actor != "agent" || record.completed_ms.is_some() {
            continue;
        }
        record.completed_ms = Some(now);
        record.outcome = if record.executed {
            "unknown"
        } else {
            "not_executed"
        }
        .to_owned();
        crate::append_session_event(dispatch, shell_command_event(session, &record))?;
    }
    for (call_id, call) in started {
        let name = call
            .payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_owned();
        let mut payload = serde_json::json!({
            "tool_call_id": call_id,
            "name": name,
            "status": "interrupted",
            "result": {
                "ok": false,
                "error": {
                    "code": "interrupted",
                    "message": "the session ended before this call returned; its outcome is unknown",
                },
            },
            "_timeline_type": "tool_result",
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        if let Some(capability_id) = call.payload.get("capability_id") {
            payload.insert("capability_id".to_owned(), capability_id.clone());
        }
        dispatch.append_trusted_event(Event::from_draft(
            &next_event_id("interrupted"),
            now,
            DraftEvent {
                event_type: TOOL_FAILED_EVENT.to_owned(),
                source: "ansi".to_owned(),
                payload,
                idempotency_key: None,
                caused_by: Some(call.id.clone()),
                session_id: call.session_id.clone(),
                run_id: call.run_id.clone(),
                turn_id: call.turn_id.clone(),
            },
        ))?;
    }
    Ok(())
}
