//! An intent precedes each destructive step. Startup can finish that intent
//! without touching newer turns or listeners. Only live commands signal workers.
use super::*;
use crate::runtime_services::Delegation;
use ansi_dispatch::{CancellationIdentities, CancellationStatus, QueueItemStatus};

#[derive(Default)]
struct Boundary {
    turns: u64,
    listeners: Option<u64>,
}

/// Repeated cancellations may overlap. A later plain cancellation does not
/// extend an earlier tree's authority over waits or watches.
#[derive(Default)]
pub(super) struct CancellationPlan(BTreeMap<String, Boundary>);

impl CancellationPlan {
    pub(super) fn include(&mut self, sessions: BTreeSet<String>, tree: bool, cutoff: u64) {
        for session in sessions {
            let b = self.0.entry(session).or_default();
            b.turns = b.turns.max(cutoff);
            if tree {
                b.listeners = Some(b.listeners.unwrap_or_default().max(cutoff));
            }
        }
    }

    pub(super) fn apply(&self, dispatch: &mut Dispatch, reason: &str) -> Result<(), RuntimeError> {
        if self.0.values().any(|b| b.listeners.is_some()) {
            for wait in dispatch.list_active_waits()? {
                if self
                    .0
                    .get(wait.session_id().as_str())
                    .and_then(|b| b.listeners)
                    .is_some_and(|end| wait.created_cursor() <= end)
                {
                    dispatch.cancel_resource(
                        wait.handle(),
                        Some("job subtree cancelled"),
                        None,
                        None,
                        runtime_identity(current_time_ms()?),
                    )?;
                }
            }
        }
        for (session, boundary) in &self.0 {
            if let Some(end) = boundary.listeners {
                for watch in dispatch.list_watches(&session.parse()?)? {
                    if watch.created_cursor() <= end {
                        dispatch.remove_watch(
                            watch.handle(),
                            "job subtree cancelled",
                            &runtime_identity(current_time_ms()?),
                        )?;
                    }
                }
            }
            for turn in crate::Projection::new(dispatch).turns(session)? {
                if turn.input_cursor() > boundary.turns
                    || matches!(
                        turn.status(),
                        QueueItemStatus::Cancelled
                            | QueueItemStatus::Failed
                            | QueueItemStatus::DeadLettered
                            | QueueItemStatus::Completed
                            | QueueItemStatus::Unhandled
                    )
                {
                    continue;
                }
                let now = current_time_ms()?;
                dispatch.cancel_queue_item(
                    turn.id(),
                    Some(session),
                    Some(reason),
                    CancellationIdentities::new(runtime_identity(now), runtime_identity(now)),
                )?;
            }
        }
        Ok(())
    }
}

pub(super) fn cancel_child_turns(
    dispatch: &mut Dispatch,
    descendants: Option<&Tree<'_>>,
    roots: BTreeSet<String>,
    reason: &str,
) -> Result<BTreeSet<String>, RuntimeError> {
    let tree = descendants.is_some();
    let sessions = match descendants {
        Some(index) => index.expand(roots.clone()),
        None => roots.clone(),
    };
    // Write roots first so the first durable tree fact covers every descendant
    // even if the actor stops before any of the per-child appends.
    for session in roots.iter().chain(sessions.difference(&roots)) {
        append_child_fact(
            dispatch,
            "cancelled",
            session,
            session,
            serde_json::json!({"reason":reason,"tree":tree}),
            None,
        )?;
    }
    let mut plan = CancellationPlan::default();
    plan.include(sessions.clone(), tree, u64::MAX);
    plan.apply(dispatch, "job subtree cancelled")?;
    Ok(sessions)
}

pub(super) fn cancel(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    children: &[Delegation],
    id: &SessionId,
    scope: Scope,
    reason: Option<&str>,
) -> Result<(), RuntimeError> {
    let session = id.as_str();
    let (roots, descendants, why, run) = match scope {
        Scope::Run(requested) => {
            let now = current_time_ms()?;
            let outcome = dispatch.cancel_run(
                &requested,
                Some(session),
                Some(reason.unwrap_or("explicit run cancellation")),
                CancellationIdentities::new(runtime_identity(now), runtime_identity(now)),
            )?;
            if matches!(
                outcome.status(),
                CancellationStatus::AlreadyTerminal | CancellationStatus::Unknown
            ) {
                return Ok(());
            }
            let Some(item) = outcome.queue_item_id() else {
                return Ok(());
            };
            let Some(item) = dispatch.queue_item(item)? else {
                return Ok(());
            };
            // Queued work has no attempt and cannot have admitted children.
            let Some(run) = crate::Projection::new(dispatch).turn_run(&item)? else {
                return Ok(());
            };
            append_child_fact(
                dispatch,
                "run_cancelled",
                session,
                session,
                serde_json::json!({"run":run}),
                Some(format!("job-run-cancel:{run}")),
            )?;
            let index = Tree::new(children);
            (
                index.spawned_by(&run),
                Some(index),
                "explicit subtree cancellation",
                Some(run),
            )
        }
        Scope::Session => (
            BTreeSet::from([session.to_owned()]),
            None,
            "explicit session cancellation",
            None,
        ),
        Scope::Subtree => (
            BTreeSet::from([session.to_owned()]),
            Some(Tree::new(children)),
            "explicit subtree cancellation",
            None,
        ),
    };
    let sessions = cancel_child_turns(dispatch, descendants.as_ref(), roots, why)?;
    for active in state.active_agents.values() {
        if sessions.contains(&active.session) || run.as_ref() == Some(&active.run) {
            let _cancelled = active
                .cancellation
                .cancel(ansi_agent::AbortReason::Cancelled);
        }
    }
    Ok(())
}
