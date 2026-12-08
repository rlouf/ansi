//! What a turn lends while it waits for work it delegated.
//!
//! A turn that reads the answer of a session below it in its job tree does
//! nothing until that answer exists. While it waits:
//!
//! - a delegated turn does not count against the delegated lane or against
//!   its tree's executing limit, so the work it waits for can start even
//!   when every slot is held by a turn that waits;
//! - a turn that holds locks the awaited work needs gives them up, and has
//!   them back before its read returns the answer.
//!
//! The turn keeps its claim throughout and its lease is renewed as usual.
//! Which turns lend is live state rebuilt from the parked reads on every
//! refresh pass; none of it is journaled.

use ansi_dispatch::QueueItem;

use super::*;
use crate::agents::{ParkedRead, turn_is_over};
use crate::runtime_services::Delegation;

/// Brings what each running turn lends in line with the reads it has parked,
/// before the lanes are filled. Returns whether a parked read may now go on.
pub(in crate::runtime) fn settle_blocked_reads(
    dispatch: &mut Dispatch,
    state: &mut ActorState,
) -> Result<bool, RuntimeError> {
    // A turn that is gone cannot take its locks back; whoever still reads
    // through its namespace must not wait for that.
    let mut woken = false;
    for session in state.blocked.suspended() {
        let suspended = state
            .active_agents
            .values()
            .any(|active| active.locks_suspended && active.session == session);
        if !suspended {
            state.blocked.restore(&session);
            woken = true;
        }
    }
    let waiting = state.blocked.waiting();
    let lending = state
        .active_agents
        .values()
        .any(|active| active.lent || active.locks_suspended);
    if waiting.is_empty() && !lending {
        return Ok(woken);
    }
    let children = state.children(dispatch)?;
    let tree = Tree::new(&children);
    let now_ms = current_time_ms()?;
    let stopping = state.stopping.is_some();
    for active in state.active_agents.values_mut() {
        let awaited = if stopping || active.lease_failure.is_some() {
            Vec::new()
        } else {
            awaited_turns(dispatch, &tree, &waiting, &active.session)?
        };
        if awaited.is_empty() {
            active.lent = false;
            if active.locks_suspended && dispatch.resume_claim_locks(&active.claim, now_ms)? {
                active.locks_suspended = false;
                state.blocked.restore(&active.session);
                for waiter in active.lock_waiters.drain(..) {
                    let _sent = waiter.send(());
                }
                woken = true;
            }
            continue;
        }
        // Only the delegated lane can fill up with turns that wait for one
        // another: a root turn's children run in a lane of their own.
        active.lent = active.lane == QueueLane::Delegated;
        if active.locks_suspended {
            continue;
        }
        let Some(own) = dispatch.queue_item(active.claim.queue_item_id())? else {
            continue;
        };
        if own.lock_keys().is_empty()
            || !subtree_needs_locks(dispatch, &tree, &awaited, own.lock_keys())?
        {
            continue;
        }
        let reads: Vec<u64> = awaited.iter().map(|(read, _item)| read.id).collect();
        // The readers learn of the suspension before the locks are free, so
        // none of them returns an answer in between.
        if !state.blocked.suspend(&active.session, &reads) {
            continue;
        }
        if dispatch.suspend_claim_locks(&active.claim, now_ms)? {
            active.locks_suspended = true;
        } else {
            // The claim is no longer current, so there was nothing to give
            // up. A read that found its answer meanwhile must look again.
            state.blocked.restore(&active.session);
            woken = true;
        }
    }
    Ok(woken)
}

/// Who delegated to whom, among the sessions a parent admitted.
struct Tree<'a> {
    parents: BTreeMap<&'a str, &'a str>,
}

impl<'a> Tree<'a> {
    fn new(children: &'a [Delegation]) -> Self {
        Self {
            parents: children
                .iter()
                .map(|child| (child.session_id.as_str(), child.parent_session.as_str()))
                .collect(),
        }
    }

    /// Whether `ancestor` delegated to `session`, directly or through
    /// sessions it delegated to.
    fn descends_from(&self, session: &str, ancestor: &str) -> bool {
        let mut current = session;
        for _level in 0..self.parents.len() {
            let Some(parent) = self.parents.get(current) else {
                return false;
            };
            if *parent == ancestor {
                return true;
            }
            current = parent;
        }
        false
    }

    /// `session` and every session below it.
    fn subtree<'b>(&'b self, session: &'b str) -> impl Iterator<Item = &'b str> {
        std::iter::once(session).chain(
            self.parents
                .keys()
                .copied()
                .filter(move |child| self.descends_from(child, session)),
        )
    }
}

/// The unfinished turns `session` waits for: those of sessions below it in
/// its job tree whose answer one of its reads is parked on. Empty when one
/// of its reads has its answer and only waits for the locks.
fn awaited_turns(
    dispatch: &Dispatch,
    tree: &Tree<'_>,
    waiting: &[ParkedRead],
    session: &str,
) -> Result<Vec<(ParkedRead, QueueItem)>, RuntimeError> {
    let mut awaited = Vec::new();
    for read in waiting.iter().filter(|read| read.reader == session) {
        if read.ready {
            return Ok(Vec::new());
        }
        if !tree.descends_from(&read.target, session) {
            continue;
        }
        let Ok(id) = read.queue_item.parse::<QueueItemId>() else {
            continue;
        };
        let Some(item) = dispatch.queue_item(&id)? else {
            continue;
        };
        if !turn_is_over(item.status()) {
            awaited.push((read.clone(), item));
        }
    }
    Ok(awaited)
}

/// Whether an unfinished turn of an awaited session, or of a session below
/// one, is held back by one of `keys`.
fn subtree_needs_locks(
    dispatch: &Dispatch,
    tree: &Tree<'_>,
    awaited: &[(ParkedRead, QueueItem)],
    keys: &[String],
) -> Result<bool, RuntimeError> {
    let needs = |item: &QueueItem| {
        !turn_is_over(item.status()) && item.lock_keys().iter().any(|key| keys.contains(key))
    };
    for (read, item) in awaited {
        if needs(item) {
            return Ok(true);
        }
        for session in tree.subtree(&read.target) {
            let Ok(id) = session.parse::<ansi_dispatch::SessionId>() else {
                continue;
            };
            if dispatch.list_session_queue_items(&id)?.iter().any(needs) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Holds `reply` until the turn of `session` has its locks. A turn that
/// starts a command is not waiting, whatever reads an earlier command left
/// parked, so those stop counting first. Returns whether the batch owes a
/// refresh.
pub(in crate::runtime) fn hold_locks(
    state: &mut ActorState,
    session: &str,
    reply: mpsc::Sender<()>,
) -> bool {
    let left_behind = state.blocked.begin_command(session);
    let lending = state
        .active_agents
        .values_mut()
        .find(|active| active.session == session && (active.lent || active.locks_suspended));
    match lending {
        Some(active) if active.locks_suspended => {
            active.lock_waiters.push(reply);
            true
        }
        Some(_lent) => {
            let _sent = reply.send(());
            true
        }
        None => {
            let _sent = reply.send(());
            left_behind
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_services::{ChildWorkspace, TreeLimits};

    fn delegation(session: &str, parent: &str) -> Delegation {
        Delegation {
            session_id: session.to_owned(),
            key: session.to_owned(),
            parent_session: parent.to_owned(),
            root_session: "root".to_owned(),
            parent_run: None,
            parent_cursor: 0,
            depth: 1,
            limits: TreeLimits::default(),
            objective: "work".to_owned(),
            revision_id: "revision".to_owned(),
            agent: "worker".to_owned(),
            workspace: ChildWorkspace {
                directory: PathBuf::from("/workspace"),
                cwd: PathBuf::from("/workspace"),
            },
        }
    }

    #[test]
    fn a_session_descends_from_every_session_above_it_in_its_tree() {
        let children = [
            delegation("child", "root"),
            delegation("grandchild", "child"),
            delegation("other", "elsewhere"),
        ];
        let tree = Tree::new(&children);
        assert!(tree.descends_from("child", "root"));
        assert!(tree.descends_from("grandchild", "root"));
        assert!(tree.descends_from("grandchild", "child"));
        assert!(!tree.descends_from("child", "grandchild"));
        assert!(!tree.descends_from("root", "root"));
        assert!(!tree.descends_from("other", "root"));
        assert!(!tree.descends_from("unknown", "root"));
        assert_eq!(
            tree.subtree("root").collect::<Vec<_>>(),
            ["root", "child", "grandchild"]
        );
        assert_eq!(
            tree.subtree("grandchild").collect::<Vec<_>>(),
            ["grandchild"]
        );
    }
}
