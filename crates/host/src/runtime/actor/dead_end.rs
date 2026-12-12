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
        .workers
        .session(reader)
        .filter(|a| a.lane == QueueLane::Delegated)
    else {
        return Ok(None);
    };
    if state.workers.session(target).is_some() {
        return Ok(None);
    }
    let Ok(target_id) = target.parse::<ansi_dispatch::SessionId>() else {
        return Ok(None);
    };
    let Some(queued) = dispatch
        .list_session_queue_items(&target_id)?
        .into_iter()
        .find(|item| {
            ansi_session::delegation::SessionStatus::from(item.status())
                == ansi_session::delegation::SessionStatus::Queued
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
    let conflict = queued.lock_keys().iter().find(|key| held.contains(*key));
    let lane_full = state.workers.count(QueueLane::Delegated) >= state.lanes.delegated;
    // Inspect tree capacity only when the cheaper checks permit a read.
    let tree_full = conflict.is_none()
        && !lane_full
        && saturated_delegated_sessions(dispatch, state)?.contains(target);
    Ok(blocking_reason(
        conflict.map(String::as_str),
        lane_full,
        tree_full,
    ))
}

fn blocking_reason(conflict: Option<&str>, lane_full: bool, tree_full: bool) -> Option<String> {
    match (conflict, lane_full, tree_full) {
        (Some(key), _, _) => Some(format!("it needs the lock {key:?}, which this turn holds")),
        (_, true, _) => {
            Some("no delegated slot is free for it while this turn holds one".to_owned())
        }
        (_, _, true) => Some(
            "its job tree already runs as many turns as it may, this one among them".to_owned(),
        ),
        _ => None,
    }
}

#[test]
fn blocking_reads_report_the_specific_resource_first() {
    assert!(
        blocking_reason(Some("workspace"), true, true)
            .unwrap()
            .contains("workspace")
    );
    assert!(blocking_reason(None, true, true).unwrap().contains("slot"));
    assert!(blocking_reason(None, false, true).unwrap().contains("tree"));
    assert!(blocking_reason(None, false, false).is_none());
}
