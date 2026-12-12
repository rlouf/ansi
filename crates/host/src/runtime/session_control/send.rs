//! First messages and follow-ups share submission, but only a new turn
//! needs capacity, a retained revision and fresh durable identities.
use super::*;
use crate::runtime_services::Delegation;
use ansi_dispatch::QueueItem;

pub(super) fn submit(
    dispatch: &mut Dispatch,
    state: &ActorState,
    caller: &Caller,
    message: Message,
    children: &[Delegation],
) -> Result<Reply, RuntimeError> {
    // A new session's id cannot be looked up as a prefix.
    let resolved = if message.agent.is_some() {
        message.id.parse::<SessionId>()?
    } else {
        Selector::Existing(&message.id).resolve(dispatch)?
    };
    let id = resolved.as_str();
    let delegation = children.iter().find(|child| child.session_id == id);
    if state.stopping.is_some() {
        return Err(Rejection::Stopping.into());
    }
    caller.send(delegation.map(|d| d.parent_session.as_str()))?;

    let retry_key = message
        .key
        .as_deref()
        .filter(|k| !k.is_empty())
        .map(|key| format!("job-send:{id}:{key}"));
    if let Some(key) = &retry_key
        && let Some(queued) = prior_submission(dispatch, id, key, &message)?
    {
        return Ok(Reply::Sent {
            session: Box::new(session_summary(dispatch, id, delegation)?),
            queued,
        });
    }
    if let Some(child) = delegation {
        let used = tree_outstanding(dispatch, children, &child.root_session)?;
        if used >= child.limits.max_outstanding {
            return Err(RuntimeError::new(
                "the delegation tree reached its outstanding turn limit",
            ));
        }
    }
    let turn_number = dispatch.session_turn_count(id)? + 1;
    let last = dispatch.session_turn(id, None)?;
    let latest = last
        .as_ref()
        .map(|turn| -> Result<_, RuntimeError> {
            let event = dispatch
                .get_event(turn.event_id())?
                .ok_or_else(|| RuntimeError::new("the session's request is missing"))?;
            Ok((turn, event))
        })
        .transpose()?;

    let is_guest = matches!(caller, Caller::Guest(_));
    let Message {
        agent,
        revision_id,
        context,
        text,
        input,
        ..
    } = message;
    let Pins {
        agent_slug,
        revision_id,
        context,
    } = pins(
        agent,
        revision_id,
        context,
        latest.as_ref(),
        is_guest,
        state.project.revision.revision_id(),
    )?;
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
            cwd: crate::runtime::agent_base_directory(agent, revision.project_root()),
        };
        serde_json::to_value(invocation)?
            .as_object()
            .cloned()
            .ok_or_else(|| RuntimeError::new("invalid standalone invocation context"))?
    } else {
        context
    };
    let run_id = format!("run-{}", next_uuid());
    let request = ansi_dispatch::SessionMessageRequest::new(
        &text,
        &agent_slug,
        resolved.clone(),
        revision_id,
        run_id.parse::<ansi_dispatch::RunId>()?,
    )
    .with_context(context)
    .with_input(input)
    .with_lock_keys(agent.locks.clone());
    let request = match retry_key {
        Some(key) => request.with_idempotency_key(key),
        None => request,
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
    Ok(Reply::Sent {
        session: Box::new(session_summary(dispatch, id, delegation)?),
        queued: Queued {
            turn: turn_number,
            event_id: queued.event_id().to_owned(),
            queue_item_id: queued.queue_item_id().as_str().to_owned(),
            run_id: run_id.to_owned(),
        },
    })
}

fn prior_submission(
    dispatch: &Dispatch,
    session: &str,
    key: &str,
    message: &Message,
) -> Result<Option<Queued>, RuntimeError> {
    let Some(event) = dispatch.event_by_idempotency_key(key)? else {
        return Ok(None);
    };
    // Only a retry needs the original ordinal. Keep it scoped to this session.
    let turns = crate::Projection::new(dispatch).turns(session)?;
    if let Some((index, turn)) = turns
        .iter()
        .enumerate()
        .find(|(_, turn)| turn.event_id() == event.id)
    {
        same_request(message, turn, &event)?;
        let run = event
            .run_id
            .ok_or_else(|| RuntimeError::new("the retained request has no run id"))?;
        return Ok(Some(Queued {
            turn: index + 1,
            event_id: turn.event_id().to_owned(),
            queue_item_id: turn.id().as_str().to_owned(),
            run_id: run,
        }));
    }
    Ok(None)
}

// Optional overrides only participate when the client supplied them.
fn same_request(message: &Message, turn: &QueueItem, event: &Event) -> Result<(), RuntimeError> {
    if event.payload.get("message").and_then(Value::as_str) != Some(message.text.as_str())
        || message.input.as_ref() != event.payload.get("input").and_then(Value::as_object)
        || message
            .agent
            .as_deref()
            .is_some_and(|agent| agent != turn.target_agent())
        || message
            .revision_id
            .as_deref()
            .is_some_and(|revision| Some(revision) != turn.project_revision())
        || message.context.as_ref().is_some_and(|context| {
            Some(context) != event.payload.get("context").and_then(Value::as_object)
        })
    {
        return Err(Rejection::Conflict("submission key already names a different request").into());
    }

    Ok(())
}

#[derive(Debug)]
struct Pins {
    agent_slug: String,
    revision_id: String,
    context: Map<String, Value>,
}

fn pins(
    agent: Option<String>,
    revision_id: Option<String>,
    context: Option<Map<String, Value>>,
    latest: Option<&(&QueueItem, Event)>,
    is_guest: bool,
    current_revision: &str,
) -> Result<Pins, RuntimeError> {
    let agent_slug = match latest {
        Some((turn, _event)) => turn.target_agent().to_owned(),
        None => agent
            .filter(|agent| !agent.is_empty())
            .ok_or_else(|| RuntimeError::new("the session has no turns"))?,
    };
    let revision_id = match revision_id {
        Some(revision_id) if !revision_id.is_empty() => revision_id,
        None if latest.is_none() && !is_guest => current_revision.to_owned(),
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
                InvocationContext::from_value(Some(&value)).map_err(RuntimeError::new)?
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

    Ok(Pins {
        agent_slug,
        revision_id,
        context,
    })
}

#[test]
fn first_turn_needs_an_agent_and_a_trusted_revision() {
    assert!(pins(None, None, None, None, false, "current").is_err());
    let agent = Some("worker".to_owned());
    assert!(pins(agent.clone(), None, None, None, true, "current").is_err());
    assert_eq!(
        pins(agent.clone(), None, None, None, false, "current")
            .unwrap()
            .revision_id,
        "current"
    );
    assert_eq!(
        pins(
            agent,
            Some("retained".to_owned()),
            None,
            None,
            false,
            "current"
        )
        .unwrap()
        .revision_id,
        "retained"
    );
}
