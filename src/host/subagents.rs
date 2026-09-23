//! Projects descendant turns into live subagent counts.

use std::collections::{BTreeMap, BTreeSet};

use ansi_dispatch::{DispatchError, QueueItemId, QueueItemStatus, queue_item_id};
use ansi_journal::EventFilter;

use crate::interpreter::SubagentActivity;

use super::{JournalRead, SubmittedTurn};

pub(super) struct Subagents {
    parent: String,
    runs: BTreeSet<String>,
    cursor: Option<u64>,
    children: BTreeMap<String, BTreeMap<String, (String, QueueItemId)>>,
}

impl Subagents {
    pub(super) fn new(
        journal: &dyn JournalRead,
        parent: &str,
        turn: &SubmittedTurn,
    ) -> Result<Self, DispatchError> {
        let cursor = match journal.queue_item(&turn.queue_item_id)? {
            Some(item) => journal
                .get_event(item.event_id())?
                .and_then(|event| event.cursor),
            None => None,
        };
        let mut tracker = Self {
            parent: parent.to_owned(),
            runs: BTreeSet::from([turn.run_id.clone()]),
            cursor,
            children: BTreeMap::new(),
        };
        tracker.refresh_runs(journal, &turn.queue_item_id)?;
        Ok(tracker)
    }

    pub(super) fn refresh_runs(
        &mut self,
        journal: &dyn JournalRead,
        turn: &QueueItemId,
    ) -> Result<(), DispatchError> {
        for attempt in journal.attempts_for(turn)? {
            if let Some(run) = attempt.run_id() {
                self.runs.insert(run.as_str().to_owned());
            }
        }
        Ok(())
    }

    pub(super) fn read(
        &mut self,
        journal: &dyn JournalRead,
    ) -> Result<SubagentActivity, DispatchError> {
        for event in journal.list_events(&EventFilter {
            event_type: Some(ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED.to_owned()),
            after_cursor: self.cursor,
            ..EventFilter::default()
        })? {
            let Some(child) = super::runtime_services::delegation_of(&event)? else {
                self.cursor = event.cursor;
                continue;
            };
            if let Some(run) = child.parent_run {
                self.children
                    .entry(child.parent_session)
                    .or_default()
                    .entry(child.session_id)
                    .or_insert_with(|| (run, queue_item_id(&event.id, &child.agent)));
            }
            self.cursor = event.cursor;
        }
        let mut counts = SubagentActivity::default();
        let mut pending = vec![self.parent.as_str()];
        let mut visited = BTreeSet::from([self.parent.as_str()]);
        while let Some(parent) = pending.pop() {
            let Some(children) = self.children.get(parent) else {
                continue;
            };
            for (session, (run, id)) in children {
                if parent == self.parent && !self.runs.contains(run) {
                    continue;
                }
                if !visited.insert(session.as_str()) {
                    continue;
                }
                let Some(item) = journal.queue_item(id)? else {
                    return Err(DispatchError::CorruptJournal {
                        cursor: None,
                        field: "subagent.queue_item",
                    });
                };
                count_status(&mut counts, item.status());
                pending.push(session.as_str());
            }
        }
        Ok(counts)
    }
}

fn count_status(counts: &mut SubagentActivity, status: QueueItemStatus) {
    match status {
        QueueItemStatus::Pending | QueueItemStatus::Available | QueueItemStatus::RetryScheduled => {
            counts.queued += 1
        }
        QueueItemStatus::Claimed => counts.running += 1,
        QueueItemStatus::Completed => counts.completed += 1,
        QueueItemStatus::Failed | QueueItemStatus::DeadLettered | QueueItemStatus::Unhandled => {
            counts.failed += 1
        }
        QueueItemStatus::Cancelled => counts.cancelled += 1,
    }
}

#[cfg(test)]
mod tests;
