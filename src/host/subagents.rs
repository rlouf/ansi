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
        for attempt in journal.list_attempts()? {
            if attempt.queue_item_id() == turn
                && let Some(run) = attempt.run_id()
            {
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
            event_type: Some("session.message.requested".to_owned()),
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
mod tests {
    use super::*;
    use ansi_dispatch::{
        ClaimToken, Dispatch, RuntimeEventIdentity, SessionMessageIdentities, SessionMessageRequest,
    };
    use serde_json::json;

    fn submit(
        dispatch: &mut Dispatch,
        session: &str,
        agent: &str,
        parent: Option<(&str, &str)>,
    ) -> SubmittedTurn {
        let mut request = SessionMessageRequest::new(
            "work",
            agent,
            session.parse().unwrap(),
            "revision",
            format!("run-{session}").parse().unwrap(),
        );
        if let Some((parent, run)) = parent {
            request = request.with_context(json!({
                "mode": "delegated",
                "delegation": {
                    "session_id": session, "key": session, "parent_session": parent,
                    "root_session": "parent", "parent_run": run, "parent_cursor": 0,
                    "depth": 1, "limits": {}, "objective": "work", "revision_id": "revision",
                    "agent": agent, "history_notice": null, "strict_filter": false,
                    "workspace": {"repository": "/repo", "original_head": "head", "input_snapshot": "head", "branch": "branch", "directory": "/repo", "cwd": "/repo"}
                }
            }).as_object().unwrap().clone());
        }
        let submitted = dispatch
            .submit_session_message(
                &request,
                SessionMessageIdentities::new(
                    RuntimeEventIdentity::new(format!("{session}-wait"), 1).unwrap(),
                    RuntimeEventIdentity::new(format!("{session}-request"), 2).unwrap(),
                    RuntimeEventIdentity::new(format!("{session}-available"), 3).unwrap(),
                ),
            )
            .unwrap();
        SubmittedTurn {
            queue_item_id: submitted.queue_item_id().clone(),
            run_id: submitted.run_id().as_str().to_owned(),
        }
    }

    #[test]
    fn tracks_current_lineage_incrementally_without_double_counting() {
        let mut journal = Dispatch::open_in_memory().unwrap();
        submit(
            &mut journal,
            "old-child",
            "other",
            Some(("parent", "previous-run")),
        );
        let turn = submit(&mut journal, "parent", "parent-agent", None);
        let mut tracker = Subagents::new(&journal, "parent", &turn).unwrap();
        assert_eq!(tracker.read(&journal).unwrap(), SubagentActivity::default());
        submit(
            &mut journal,
            "child",
            "worker",
            Some(("parent", &turn.run_id)),
        );
        submit(
            &mut journal,
            "unrelated",
            "other",
            Some(("elsewhere", &turn.run_id)),
        );
        submit(
            &mut journal,
            "grandchild",
            "other",
            Some(("child", "run-child")),
        );
        submit(
            &mut journal,
            "unrelated-grandchild",
            "other",
            Some(("unrelated", "run-unrelated")),
        );
        submit(
            &mut journal,
            "old-grandchild",
            "other",
            Some(("old-child", "run-old-child")),
        );
        let expected = SubagentActivity {
            queued: 2,
            ..SubagentActivity::default()
        };
        assert_eq!(tracker.read(&journal).unwrap(), expected);
        assert_eq!(tracker.read(&journal).unwrap(), expected);
        for index in 0..5 {
            let claim = journal
                .claim_next_queue_item(
                    "worker",
                    ClaimToken::new(format!("claim-{index}")).unwrap(),
                    1000,
                    100,
                )
                .unwrap()
                .unwrap();
            if claim.queue_item_id() == &queue_item_id("child-request", "worker") {
                break;
            }
        }
        assert_eq!(
            tracker.read(&journal).unwrap(),
            SubagentActivity {
                running: 1,
                queued: 1,
                ..SubagentActivity::default()
            }
        );
        submit(
            &mut journal,
            "great-grandchild",
            "other",
            Some(("grandchild", "run-grandchild")),
        );
        submit(
            &mut journal,
            "child-two",
            "worker",
            Some(("parent", &turn.run_id)),
        );
        assert_eq!(
            tracker.read(&journal).unwrap(),
            SubagentActivity {
                running: 1,
                queued: 3,
                ..SubagentActivity::default()
            }
        );
        submit(
            &mut journal,
            "retry-child",
            "worker",
            Some(("parent", "retry-run")),
        );
        assert_eq!(tracker.read(&journal).unwrap().queued, 3);
        tracker.runs.insert("retry-run".to_owned());
        assert_eq!(tracker.read(&journal).unwrap().queued, 4);
    }

    #[test]
    fn accounts_for_every_queue_state_without_counting_failures_as_completed() {
        let mut counts = SubagentActivity::default();
        for status in QueueItemStatus::ALL {
            count_status(&mut counts, status);
        }
        assert_eq!(
            counts,
            SubagentActivity {
                running: 1,
                queued: 3,
                completed: 1,
                failed: 3,
                cancelled: 1
            }
        );
    }
}
