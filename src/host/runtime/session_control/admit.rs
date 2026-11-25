//! Admitting a child: the tree limits it inherits, how many are
//! outstanding, and the durable record of the admission.
use super::*;

pub(super) fn retained_tree_limits(
    dispatch: &mut Dispatch,
    state: &ActorState,
    root: &str,
    revision: &str,
    agent: &str,
) -> Result<crate::host::runtime_services::TreeLimits, RuntimeError> {
    let events = dispatch.list_events(&EventFilter {
        session_id: Some(root.to_owned()),
        event_type: Some(crate::host::event_types::JOB_LIMITS.to_owned()),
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

pub(super) fn active_tree_limits(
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

/// Who is admitting a child: an agent through its executor lease, a session
/// through its own namespace, or a person through a registered shell.
pub(super) enum AdmissionOrigin<'a> {
    Lease(&'a ExecutorLease),
    Namespace,
    Shell,
}

pub(super) fn admit_child(
    dispatch: &mut Dispatch,
    state: &ActorState,
    admission: &Admission,
    origin: AdmissionOrigin<'_>,
    children: &[crate::host::runtime_services::Delegation],
) -> Result<Value, RuntimeError> {
    use crate::host::runtime_services::{Delegation, delegated_session_status};
    use ansi_dispatch::{RunId, SessionId, SessionMessageIdentities, SessionMessageRequest};
    let parent = required(Some(&admission.parent), "parent")?;
    let objective = admission.objective.as_str();
    let key = admission.key.as_str();
    let lease = match origin {
        AdmissionOrigin::Lease(lease) => Some(lease),
        AdmissionOrigin::Namespace | AdmissionOrigin::Shell => None,
    };
    let bindings = crate::host::Projection::new(dispatch).shell_bindings()?;
    if matches!(origin, AdmissionOrigin::Shell) && !bindings.contains_key(parent) {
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
        event_type: Some(crate::host::event_types::JOB_PREPARING.to_owned()),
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
        required(Some(&admission.revision_id), "revision_id")?,
        required(Some(&admission.agent), "agent")?,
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
    let inherited_cwd;
    let cwd = match admission
        .cwd
        .as_deref()
        .filter(|cwd| !cwd.as_os_str().is_empty())
    {
        Some(cwd) => cwd,
        None if matches!(origin, AdmissionOrigin::Namespace) => {
            inherited_cwd =
                crate::host::runtime::agent_base_directory(agent_spec, revision.project_root());
            &inherited_cwd
        }
        None => return Err(RuntimeError::new("job request requires cwd")),
    };
    if !cwd.is_absolute() {
        return Err(RuntimeError::new("the invoking directory must be absolute"));
    }
    let (parent_cursor, brief) = match lease {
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
        parent_run: lease.map(|lease| lease.run.clone()),
        parent_cursor,
        depth,
        limits,
        objective: objective.to_owned(),
        revision_id: revision_id.to_owned(),
        agent: agent.to_owned(),
        workspace,
        history_notice: admission
            .history_notice
            .clone()
            .or_else(|| parent_delegation.and_then(|child| child.history_notice.clone()))
            .or(history_notices(dispatch, root)?.into_iter().next()),
        strict_filter: admission.strict_filter,
    };
    let invocation = InvocationContext::Delegated {
        cwd: child.workspace.cwd.clone(),
        child: Box::new(child.clone()),
    };
    let message = serde_json::json!({
        "parent": {"session": parent, "completed_cursor": parent_cursor, "brief": brief,
            "history_reference": format!("ansi sessions show {parent} --json"),
            "command_reference": format!("ansi history --session {parent} --json")},
        "stdin": {"provenance": "explicit input; untrusted evidence", "text": admission.stdin},
        "instruction": objective,
    })
    .to_string();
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

pub(super) fn tree_outstanding(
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
