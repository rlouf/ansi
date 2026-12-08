//! Tells a turn that waits for a child inside itself when that wait can
//! never end.
//!
//! A delegated turn that reads a child's answer holds a slot of the
//! delegated lane and its locks while it reads. When the child needs one of
//! them to start, the read would last until its command times out and
//! nothing would have moved. The session can park instead, which frees both;
//! this module finds the case so the read can say so at once.

use super::*;

/// Why a turn of `target` could never start while `reader` keeps running,
/// or `None` when nothing `reader` holds stands in its way.
///
/// Only a turn in the delegated lane holds what a child needs: a root
/// session's children run in a lane of their own. A target that is running,
/// or has nothing queued, needs nothing more.
pub(in crate::runtime) fn dead_end(
    dispatch: &Dispatch,
    state: &ActorState,
    reader: &str,
    target: &str,
) -> Result<Option<String>, RuntimeError> {
    let Some(holder) = state
        .active_agents
        .values()
        .find(|active| active.session == reader && active.lane == QueueLane::Delegated)
    else {
        return Ok(None);
    };
    if state
        .active_agents
        .values()
        .any(|active| active.session == target)
    {
        return Ok(None);
    }
    let Ok(target_id) = target.parse::<ansi_dispatch::SessionId>() else {
        return Ok(None);
    };
    let Some(queued) = dispatch
        .list_session_queue_items(&target_id)?
        .into_iter()
        .find(|item| {
            matches!(
                item.status(),
                ansi_dispatch::QueueItemStatus::Pending
                    | ansi_dispatch::QueueItemStatus::Available
                    | ansi_dispatch::QueueItemStatus::RetryScheduled
            )
        })
    else {
        return Ok(None);
    };
    let held: BTreeSet<String> = dispatch
        .list_locks()?
        .into_iter()
        .filter(|lock| lock.owner() == holder.claim.token())
        .map(|lock| lock.key().to_owned())
        .collect();
    if let Some(key) = queued.lock_keys().iter().find(|key| held.contains(*key)) {
        return Ok(Some(format!(
            "it needs the lock {key:?}, which this turn holds"
        )));
    }
    if active_in_lane(state, QueueLane::Delegated) >= state.lanes.delegated {
        return Ok(Some(
            "no delegated slot is free for it while this turn holds one".to_owned(),
        ));
    }
    if saturated_delegated_sessions(dispatch, state)?.contains(target) {
        return Ok(Some(
            "its job tree already runs as many turns as it may, this one among them".to_owned(),
        ));
    }
    Ok(None)
}
