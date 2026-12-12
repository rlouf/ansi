//! An intent precedes each destructive step. Startup can finish that intent
//! without touching newer turns or listeners. Only live commands signal workers.
use super::*;
use crate::runtime_services::Delegation;
use ansi_dispatch::{CancellationIdentities, CancellationStatus, QueueItemId, QueueItemStatus};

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

    pub(super) fn apply(
        &self,
        dispatch: &mut Dispatch,
        reason: &str,
    ) -> Result<BTreeSet<QueueItemId>, RuntimeError> {
        let mut claimed = BTreeSet::new();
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
                    || !ansi_session::delegation::SessionStatus::from(turn.status()).active()
                {
                    continue;
                }
                if turn.status() == QueueItemStatus::Claimed {
                    claimed.insert(turn.id().clone());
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
        Ok(claimed)
    }
}

pub(super) fn cancel_child_turns(
    dispatch: &mut Dispatch,
    descendants: Option<&Tree<'_>>,
    roots: BTreeSet<String>,
    reason: &str,
) -> Result<BTreeSet<QueueItemId>, RuntimeError> {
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
    plan.include(sessions, tree, u64::MAX);
    plan.apply(dispatch, "job subtree cancelled")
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
    let (claimed, run) = match scope {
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
            let intent = append_child_fact(
                dispatch,
                "run_cancelled",
                session,
                session,
                serde_json::json!({"run":run}),
                Some(format!("job-run-cancel:{run}")),
            )?;
            let index = Tree::new(children);
            let roots = index.spawned_by(&run);
            let claimed = if intent.inserted {
                cancel_child_turns(
                    dispatch,
                    Some(&index),
                    roots,
                    "explicit subtree cancellation",
                )?
            } else {
                // A retry can finish an interrupted cleanup, but appending
                // new child facts would move the original cutoff forward.
                let cutoff = intent
                    .event
                    .cursor
                    .ok_or_else(|| RuntimeError::new("retained run cancellation has no cursor"))?;
                let mut plan = CancellationPlan::default();
                plan.include(index.expand(roots), true, cutoff);
                plan.apply(dispatch, "job subtree cancelled")?
            };
            (claimed, Some(run))
        }
        Scope::Session => (
            cancel_child_turns(
                dispatch,
                None,
                BTreeSet::from([session.to_owned()]),
                "explicit session cancellation",
            )?,
            None,
        ),
        Scope::Subtree => (
            cancel_child_turns(
                dispatch,
                Some(&Tree::new(children)),
                BTreeSet::from([session.to_owned()]),
                "explicit subtree cancellation",
            )?,
            None,
        ),
    };
    state.workers.cancel(|active| {
        claimed.contains(active.claim.queue_item_id()) || run.as_ref() == Some(&active.run)
    });
    Ok(())
}
