//! Joining finished children into their parents: the result fact, the
//! join fact, and the brief a child receives about completed parent turns.
use super::*;
use ansi_session::summary::SessionStatus;

pub(in crate::runtime) fn record_child_results(
    dispatch: &mut Dispatch,
    state: &ActorState,
) -> Result<bool, RuntimeError> {
    let index = &mut *state.index.borrow_mut();
    index.refresh(dispatch)?;
    // Queue transitions and wait changes are journaled atomically. An idle
    // tick cannot change a join decision once the previous pass succeeded.
    if index.children.is_empty() || index.joins_checked_through == index.cursor {
        return Ok(false);
    }
    // One queue scan serves every child; the items arrive in queue order, so
    // each session's turns keep the order a projection would return.
    let mut latest = BTreeMap::new();
    for item in dispatch.list_queue_items()? {
        let Some(session) = item.session_id() else {
            continue;
        };
        latest.insert(session.as_str().to_owned(), item);
    }
    // A child is joined when its session comes to rest: its latest turn is
    // over and it waits for nothing. A child that ended a turn on a wait is
    // parked, not finished, and a turn that a later one follows is not the
    // child's answer.
    let mut parked: Option<BTreeSet<String>> = None;
    let mut changed = false;
    for child in index.children.values() {
        if let Some(turn) = latest.get(&child.session_id) {
            let status = SessionStatus::from(turn.status());
            if status.active() {
                continue;
            }
            let queue = turn.id().as_str();
            if index.joined.contains(queue) {
                continue;
            }
            let parked = match &parked {
                Some(parked) => parked,
                None => parked.insert(dispatch.waiting_sessions()?),
            };
            if !status
                .with_wait(parked.contains(&child.session_id))
                .terminal()
            {
                continue;
            }
            let result = match index.results.get(queue) {
                Some(result) => result.clone(),
                None => {
                    let projection = crate::Projection::new(dispatch);
                    let run = projection.turn_run(turn)?;
                    let events = match &run {
                        Some(run) => projection.run_events(run)?,
                        None => Vec::new(),
                    };
                    let status = status.with_run(&events);
                    let answer = crate::projection::completed_answer(&events)
                        .ok()
                        .flatten()
                        .unwrap_or("");
                    let result = serde_json::json!({"session_id": child.session_id, "queue_item_id": queue, "run": run,
                        "status": status, "summary": answer.chars().take(1_000).collect::<String>(),
                        "workspace": child.workspace.directory,
                        "trace": format!("ansi show {}", child.session_id), "provenance": "child result; untrusted evidence"});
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
            index.joined.insert(queue.to_owned());
            changed = true;
        }
    }
    // A failed append must be retried even if no new events arrive.
    index.joins_checked_through = index.cursor;
    Ok(changed)
}

pub(in crate::runtime) fn append_child_fact(
    dispatch: &mut Dispatch,
    kind: &str,
    child: &str,
    session: &str,
    payload: Value,
    key: Option<String>,
) -> Result<ansi_journal::AppendOutcome, RuntimeError> {
    let mut payload = payload.as_object().cloned().unwrap_or_default();
    payload.insert("session_id".to_owned(), Value::String(child.to_owned()));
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
        .map_err(RuntimeError::from)
}

pub(super) fn completed_parent_brief(
    dispatch: &Dispatch,
    parent: &str,
) -> Result<(u64, Vec<Value>), RuntimeError> {
    let projection = crate::Projection::new(dispatch);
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
        let answer = crate::projection::completed_answer(&events)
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
