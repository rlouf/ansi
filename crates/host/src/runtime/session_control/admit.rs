//! Admitting a child: the tree limits it inherits, how many are
//! outstanding, and the durable record of the admission.
use super::*;
use crate::runtime_services::ParentContext;

fn retained_tree_limits(
    dispatch: &mut Dispatch,
    state: &ActorState,
    root: &str,
    revision: &str,
    agent: &str,
) -> Result<crate::runtime_services::TreeLimits, RuntimeError> {
    let events = dispatch.list_events(&EventFilter {
        session_id: Some(root.to_owned()),
        event_type: Some(crate::event_types::JOB_LIMITS.to_owned()),
        ..EventFilter::default()
    })?;
    if let Some(event) = events.first() {
        return serde_json::from_value(event.payload["limits"].clone()).map_err(RuntimeError::from);
    }
    let revision = state
        .project
        .archive
        .load(revision)?
        .ok_or_else(|| RuntimeError::new("the root project revision is not retained"))?;
    let agent = revision
        .agent(agent)
        .ok_or_else(|| RuntimeError::new("the root agent is absent"))?;
    let limits =
        crate::runtime_services::TreeLimits::from_agent(agent).map_err(RuntimeError::new)?;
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

/// Who is admitting a child: a session through its own namespace, or a person
/// through a registered shell.
pub(super) enum AdmissionOrigin {
    Namespace,
    Shell,
}

pub(super) fn admit_child(
    dispatch: &mut Dispatch,
    state: &ActorState,
    admission: &Admission,
    origin: AdmissionOrigin,
    children: &[crate::runtime_services::Delegation],
) -> Result<Reply, RuntimeError> {
    use crate::runtime_services::Delegation;
    use ansi_dispatch::{RunId, SessionId, SessionMessageIdentities, SessionMessageRequest};
    let parent = admission.parent.as_str();
    if parent.is_empty() {
        return Err(RuntimeError::new("job request requires parent"));
    }
    let objective = admission.objective.as_str();
    let key = admission.key.as_str();
    let bindings = crate::Projection::new(dispatch).shell_bindings()?;
    if matches!(origin, AdmissionOrigin::Shell) && !bindings.contains_key(parent) {
        return Err(RuntimeError::new(
            "human delegation requires a registered parent shell binding",
        ));
    }
    // The mode is settled from the journal before anything is admitted: a
    // session admitted with explicit context cannot widen it for its own
    // children, whoever writes the request.
    let parent_delegation = children.iter().find(|child| child.session_id == parent);
    let parent_context = parent_delegation
        .map_or(ParentContext::Brief, |admitted| admitted.parent_context)
        .narrowed_to(admission.parent_context)
        .map_err(Rejection::Forbidden)?;
    for child in children {
        if child.parent_session == parent && child.key == key {
            if child.objective != objective {
                return Err(Rejection::Conflict(
                    "the admission key already names a different objective",
                )
                .into());
            }
            if child.parent_context != parent_context {
                return Err(Rejection::Conflict(
                    "the admission key already names a different parent context",
                )
                .into());
            }
            let first = crate::Projection::new(dispatch)
                .turns(&child.session_id)?
                .into_iter()
                .next()
                .ok_or_else(|| RuntimeError::new("the admitted child has no turn"))?;
            let event = dispatch
                .get_event(first.event_id())?
                .ok_or_else(|| RuntimeError::new("the admitted child's request is missing"))?;
            if admission.input.as_ref() != event.payload.get("input").and_then(Value::as_object) {
                return Err(Rejection::Conflict(
                    "the admission key already names different structured input",
                )
                .into());
            }
            if admitted_stdin(&event).is_some_and(|stdin| stdin != admission.stdin) {
                return Err(
                    Rejection::Conflict("the admission key already names different stdin").into(),
                );
            }
            return Reply::status(dispatch, &child.session_id, Some(child));
        }
    }
    let revision_id = admission.revision_id.as_str();
    let revision = state
        .project
        .archive
        .load(revision_id)?
        .ok_or_else(|| RuntimeError::new("the requested project revision is not retained"))?;
    let agent = admission.agent.as_str();
    let Some(agent_spec) = revision.agent(agent) else {
        return Err(RuntimeError::new(
            "the agent is absent from the selected revision",
        ));
    };
    validate_turn_input(agent_spec, admission.input.as_ref(), true)?;
    let root = parent_delegation.map_or(parent, |child| child.root_session.as_str());
    let limits = retained_tree_limits(dispatch, state, root, revision_id, agent)?;
    let depth = parent_delegation.map_or(1, |child| child.depth + 1);
    check_capacity(depth, limits, || tree_outstanding(dispatch, children, root))?;
    let inherited_cwd;
    let cwd = match admission
        .cwd
        .as_deref()
        .filter(|cwd| !cwd.as_os_str().is_empty())
    {
        Some(cwd) => cwd,
        None if matches!(origin, AdmissionOrigin::Namespace) => {
            inherited_cwd =
                crate::runtime::agent_base_directory(agent_spec, revision.project_root());
            &inherited_cwd
        }
        None => return Err(RuntimeError::new("job request requires cwd")),
    };
    if !cwd.is_absolute() {
        return Err(RuntimeError::new("the invoking directory must be absolute"));
    }
    // Explicit context reads nothing of the parent: no turns, no commands,
    // and no pointer to either. The lineage below keeps its identifiers.
    let mut message = Map::new();
    let parent_cursor = match parent_context {
        ParentContext::Brief => {
            let (cursor, brief) = completed_parent_brief(dispatch, parent)?;
            message.insert(
                "parent".to_owned(),
                serde_json::json!({"session": parent, "completed_cursor": cursor, "brief": brief,
                    "history_reference": format!("ansi show {parent} --json"),
                    "command_reference": format!("ansi history --session {parent} --json")}),
            );
            cursor
        }
        ParentContext::Explicit => 0,
    };
    message.insert(
        "stdin".to_owned(),
        serde_json::json!({"provenance": "explicit input; untrusted evidence", "text": admission.stdin}),
    );
    message.insert("instruction".to_owned(), Value::from(objective));
    let id = format!("session-{}", next_uuid());
    let directory = if cwd.starts_with(revision.project_root()) {
        revision.project_root().to_path_buf()
    } else {
        cwd.to_path_buf()
    };
    let workspace = crate::runtime_services::ChildWorkspace {
        directory,
        cwd: cwd.to_path_buf(),
    };
    let now = current_time_ms()?;
    let active_parent = matches!(origin, AdmissionOrigin::Namespace)
        .then(|| state.workers.session(parent))
        .flatten();
    if let Some(active) = active_parent {
        let cancel_requested = dispatch
            .queue_item(active.claim.queue_item_id())?
            .is_some_and(|item| item.cancellation_requested_event_id().is_some());
        if ansi_agent::AbortSignal::reason(&active.cancellation).is_some() || cancel_requested {
            return Err(RuntimeError::new(
                "cannot admit a child after a durable cancellation request",
            ));
        }
    }
    let parent_run = active_parent.map(|active| active.run.clone());
    let child = Delegation {
        session_id: id.clone(),
        key: key.to_owned(),
        parent_session: parent.to_owned(),
        root_session: root.to_owned(),
        parent_run,
        parent_cursor,
        parent_context,
        depth,
        limits,
        objective: objective.to_owned(),
        revision_id: revision_id.to_owned(),
        agent: agent.to_owned(),
        workspace,
    };
    let invocation = InvocationContext::Delegated {
        cwd: child.workspace.cwd.clone(),
        child: Box::new(child.clone()),
    };
    let context = serde_json::to_value(invocation)?;
    let request = SessionMessageRequest::new(
        Value::Object(message).to_string(),
        agent,
        id.parse::<SessionId>()?,
        revision_id,
        format!("run-{}", next_uuid()).parse::<RunId>()?,
    )
    .with_context(
        context
            .as_object()
            .expect("invocation is an object")
            .clone(),
    )
    .with_input(admission.input.clone())
    .with_idempotency_key(format!("job-admit:{parent}:{key}"))
    .with_lock_keys(agent_spec.locks.clone());
    dispatch.submit_session_message(
        &request,
        SessionMessageIdentities::new(
            runtime_identity(now),
            runtime_identity(now),
            runtime_identity(now),
        ),
    )?;
    Reply::status(dispatch, &child.session_id, Some(&child))
}

/// The `stdin` a stored admission handed its child, read back from the
/// envelope this module wrote as the child's first message. A stored message
/// that is not such an envelope binds nothing, so its retries still resolve.
fn admitted_stdin(request: &Event) -> Option<Option<String>> {
    let message = request.payload.get("message")?.as_str()?;
    let envelope: Value = serde_json::from_str(message).ok()?;
    let stdin = envelope.get("stdin")?;
    Some(stdin.get("text").and_then(Value::as_str).map(str::to_owned))
}

pub(super) fn tree_outstanding(
    dispatch: &Dispatch,
    children: &[crate::runtime_services::Delegation],
    root: &str,
) -> Result<usize, RuntimeError> {
    // A child parked on a wait has no turn in the queue, and is not done.
    let parked = dispatch.waiting_sessions()?;
    let mut count = 0;
    for child in children {
        if child.root_session != root {
            continue;
        }
        if parked.contains(&child.session_id) {
            count += 1;
        }
        for turn in crate::Projection::new(dispatch).turns(&child.session_id)? {
            if ansi_session::summary::SessionStatus::from(turn.status()).active() {
                count += 1;
            }
        }
    }
    Ok(count)
}

// Checking depth first avoids a queue scan for an impossible admission.
fn check_capacity(
    depth: usize,
    limits: crate::runtime_services::TreeLimits,
    outstanding: impl FnOnce() -> Result<usize, RuntimeError>,
) -> Result<(), RuntimeError> {
    if depth > limits.max_depth {
        return Err(RuntimeError::new(format!(
            "the job tree reached its maximum depth ({})",
            limits.max_depth
        )));
    }
    if outstanding()? >= limits.max_outstanding {
        return Err(RuntimeError::new(format!(
            "the job tree reached its outstanding job limit ({})",
            limits.max_outstanding
        )));
    }
    Ok(())
}

#[test]
fn capacity_applies_only_to_new_admissions() {
    let limits = crate::runtime_services::TreeLimits::default();
    assert!(check_capacity(limits.max_depth + 1, limits, || unreachable!()).is_err());
    assert!(check_capacity(1, limits, || Ok(limits.max_outstanding)).is_err());
    assert!(check_capacity(limits.max_depth, limits, || Ok(limits.max_outstanding - 1)).is_ok());
}
