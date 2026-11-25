//! Joining finished children into their parents: the result fact, the
//! join fact, the notice that wakes the parent shell, and the brief a child
//! receives about completed parent turns.
use super::*;

pub(super) fn history_notices(
    dispatch: &Dispatch,
    root: &str,
) -> Result<Vec<PathBuf>, RuntimeError> {
    let mut paths = BTreeSet::new();
    for event in dispatch.list_events(&EventFilter {
        session_id: Some(root.to_owned()),
        event_type: Some(crate::host::event_types::JOB_HISTORY_NOTICE.to_owned()),
        ..EventFilter::default()
    })? {
        if let Some(path) = event.payload.get("path").and_then(Value::as_str) {
            paths.insert(PathBuf::from(path));
        }
    }
    Ok(paths.into_iter().collect())
}

pub(in crate::host::runtime) fn record_child_results(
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
                        .any(|event| event.event_type == crate::host::event_types::JOB_BLOCKED)
                    {
                        status = "blocked";
                    }
                    if events
                        .iter()
                        .any(|event| event.event_type == crate::host::event_types::JOB_INTERRUPTED)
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

pub(in crate::host::runtime) fn append_child_fact(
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

pub(super) fn completed_parent_brief(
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
