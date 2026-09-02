//! Records the numbered, branchable transcript of user submissions.
//!
//! Each entry pairs one user input with the durable output it produced and
//! the runtime events it appended. Persistence stores entries and branch
//! heads; user interfaces render them. This module owns neither.

mod error;
pub(crate) mod output;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::runtime::agent::UserShellInvocation;
use crate::runtime::journal::SessionEvent;

pub use self::error::{SessionError, SessionErrorKind};
use self::output::RecordedOutput;

/// Selects the I/O and context policy for a user-authored shell request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum ShellInput {
    /// Runs through the configured shell with inherited terminal streams.
    Inherited(UserShellInvocation),
    /// Runs through the semantic Bash action and captures a model-visible result.
    Captured(String),
}

impl fmt::Display for ShellInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inherited(UserShellInvocation::Interactive) => formatter.write_str("!"),
            Self::Inherited(UserShellInvocation::Command(command)) => {
                write!(formatter, "!{command}")
            }
            Self::Captured(command) => write!(formatter, "!!{command}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct TranscriptEventId(pub(crate) u64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SessionInput {
    Text(String),
    Shell(ShellInput),
    Diff,
    Recovery,
}

impl SessionInput {
    pub(crate) fn display(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Shell(ShellInput::Inherited(UserShellInvocation::Interactive)) => "!".to_owned(),
            Self::Shell(ShellInput::Inherited(UserShellInvocation::Command(command))) => {
                format!("!{command}")
            }
            Self::Shell(ShellInput::Captured(command)) => format!("!!{command}"),
            Self::Diff => "/diff".to_owned(),
            Self::Recovery => "effect recovery".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TranscriptEntry {
    pub(crate) id: TranscriptEventId,
    pub(crate) parent: Option<TranscriptEventId>,
    pub(crate) turn: Option<u64>,
    pub(crate) input: SessionInput,
    pub(crate) output: Vec<RecordedOutput>,
    pub(crate) agent_events: Vec<SessionEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionTranscript {
    catalog: BTreeMap<TranscriptEventId, TranscriptEntry>,
    pending: Vec<TranscriptEntry>,
    persisted_event_count: u64,
    branches: BTreeMap<String, Option<TranscriptEventId>>,
    active_branch: String,
}

impl SessionTranscript {
    pub(crate) fn new() -> Self {
        Self::for_branch("main".to_owned())
    }

    pub(crate) fn for_branch(name: String) -> Self {
        Self {
            catalog: BTreeMap::new(),
            pending: Vec::new(),
            persisted_event_count: 0,
            branches: BTreeMap::from([(name.clone(), None)]),
            active_branch: name,
        }
    }

    pub(crate) fn from_persisted(
        catalog: BTreeMap<TranscriptEventId, TranscriptEntry>,
        persisted_event_count: u64,
        branches: BTreeMap<String, Option<TranscriptEventId>>,
        active_branch: String,
    ) -> Self {
        Self {
            catalog,
            pending: Vec::new(),
            persisted_event_count,
            branches,
            active_branch,
        }
    }

    #[cfg(test)]
    pub(crate) fn catalog(&self) -> &BTreeMap<TranscriptEventId, TranscriptEntry> {
        &self.catalog
    }

    pub(crate) fn persisted_event_count(&self) -> u64 {
        self.persisted_event_count
    }

    pub(crate) fn set_persisted_event_count(&mut self, count: u64) {
        self.persisted_event_count = count;
    }

    pub(crate) fn branches(&self) -> &BTreeMap<String, Option<TranscriptEventId>> {
        &self.branches
    }

    pub(crate) fn active_branch(&self) -> &str {
        &self.active_branch
    }

    pub(crate) fn select_branch(&mut self, name: String, head: Option<TranscriptEventId>) {
        self.branches.insert(name.clone(), Some(head).flatten());
        self.active_branch = name;
    }

    pub(crate) fn set_active_branch(&mut self, name: &str) {
        debug_assert!(self.branches.contains_key(name));
        self.active_branch = name.to_owned();
    }

    pub(crate) fn active_head(&self) -> Option<TranscriptEventId> {
        self.branches.get(&self.active_branch).copied().flatten()
    }

    #[allow(clippy::manual_find)]
    pub(crate) fn event(&self, id: TranscriptEventId) -> Option<&TranscriptEntry> {
        if let Some(event) = self.catalog.get(&id) {
            return Some(event);
        }
        for event in &self.pending {
            if event.id == id {
                return Some(event);
            }
        }
        None
    }

    pub(crate) fn lineage(&self, head: Option<TranscriptEventId>) -> Vec<TranscriptEventId> {
        let mut lineage = Vec::new();
        let mut current = head;
        while let Some(id) = current {
            let Some(event) = self.event(id) else {
                break;
            };
            lineage.push(id);
            current = event.parent;
        }
        lineage.reverse();
        lineage
    }

    pub(crate) fn active_events(&self) -> Vec<&TranscriptEntry> {
        let mut events = Vec::new();
        for id in self.lineage(self.active_head()) {
            let Some(event) = self.event(id) else {
                continue;
            };
            events.push(event);
        }
        events
    }

    pub(crate) fn next_turn(&self) -> u64 {
        self.next_turn_at(self.active_head())
    }

    pub(crate) fn next_turn_at(&self, head: Option<TranscriptEventId>) -> u64 {
        let mut current = head;
        while let Some(id) = current {
            let Some(event) = self.event(id) else {
                return 1;
            };
            if let Some(turn) = event.turn {
                return turn.saturating_add(1);
            }
            current = event.parent;
        }
        1
    }

    pub(crate) fn append(
        &mut self,
        input: SessionInput,
        output: Vec<RecordedOutput>,
        agent_events: Vec<SessionEvent>,
        turn: Option<u64>,
    ) -> TranscriptEventId {
        let parent = self.active_head();
        let id = self.next_event_id();
        self.pending.push(TranscriptEntry {
            id,
            parent,
            turn,
            input,
            output,
            agent_events,
        });
        self.branches.insert(self.active_branch.clone(), Some(id));
        id
    }

    pub(crate) fn append_reserved(
        &mut self,
        id: TranscriptEventId,
        input: SessionInput,
        output: Vec<RecordedOutput>,
        agent_events: Vec<SessionEvent>,
        turn: Option<u64>,
    ) -> TranscriptEventId {
        let parent = self.active_head();
        self.pending.push(TranscriptEntry {
            id,
            parent,
            turn,
            input,
            output,
            agent_events,
        });
        self.branches.insert(self.active_branch.clone(), Some(id));
        id
    }

    pub(crate) fn pending(&self) -> &[TranscriptEntry] {
        &self.pending
    }

    pub(crate) fn commit_pending(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        for mut event in pending {
            if event.id.0 > self.persisted_event_count {
                let next = self
                    .persisted_event_count
                    .checked_add(1)
                    .expect("session event count must fit in u64");
                assert_eq!(
                    event.id.0, next,
                    "unreserved event ids must follow the persisted high-water mark"
                );
                self.persisted_event_count = next;
            }
            event.agent_events.clear();
            let replaced = self.catalog.insert(event.id, event);
            assert!(replaced.is_none(), "pending event id must be new");
        }
    }

    pub(crate) fn clear_catalog_agent_events(&mut self) {
        for event in self.catalog.values_mut() {
            event.agent_events.clear();
        }
    }

    fn next_event_id(&self) -> TranscriptEventId {
        let pending =
            u64::try_from(self.pending.len()).expect("pending session event count must fit in u64");
        TranscriptEventId(
            self.persisted_event_count
                .checked_add(pending)
                .and_then(|latest| latest.checked_add(1))
                .expect("session event identifier must fit in u64"),
        )
    }

    pub(crate) fn event_at_active_turn(&self, turn: u64) -> Option<TranscriptEventId> {
        for event in self.active_events() {
            if event.turn == Some(turn) {
                return Some(event.id);
            }
        }
        None
    }

    pub(crate) fn validate(&self) -> Result<(), SessionError> {
        if self.active_branch.trim().is_empty() || !self.branches.contains_key(&self.active_branch)
        {
            return Err(session_error("session log has no valid active branch"));
        }
        for (id, event) in &self.catalog {
            if id != &event.id || id.0 == 0 || id.0 > self.persisted_event_count {
                return Err(session_error("session catalog has an invalid event id"));
            }
            self.validate_event(event)?;
        }
        let mut previous = self.persisted_event_count;
        let mut pending_ids = BTreeSet::new();
        for event in &self.pending {
            if event.id.0 == 0
                || self.catalog.contains_key(&event.id)
                || !pending_ids.insert(event.id)
            {
                return Err(session_error("pending session event id is invalid"));
            }
            if event.id.0 > self.persisted_event_count
                && Some(event.id.0) != previous.checked_add(1)
            {
                return Err(session_error(
                    "pending session event identifiers are not contiguous",
                ));
            }
            self.validate_event(event)?;
            previous = previous.max(event.id.0);
        }
        let journal_end = previous;
        for (name, head) in &self.branches {
            if name.trim().is_empty() {
                return Err(session_error("session branch name cannot be empty"));
            }
            let Some(head) = head else {
                continue;
            };
            if head.0 == 0 || head.0 > journal_end {
                return Err(session_error("session branch head is invalid"));
            }
        }
        Ok(())
    }

    fn validate_event(&self, event: &TranscriptEntry) -> Result<(), SessionError> {
        if let Some(parent) = event.parent {
            if parent >= event.id {
                return Err(session_error("session event parent is not an ancestor"));
            }
            if self.event(parent).is_none() {
                return Err(session_error("session event parent does not exist"));
            }
        }
        if let Some(turn) = event.turn
            && turn != self.next_turn_at(event.parent)
        {
            return Err(session_error("session event turn number is inconsistent"));
        }
        Ok(())
    }
}

fn session_error(message: impl Into<String>) -> SessionError {
    SessionError::corrupt(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_entry(id: u64, parent: Option<u64>, turn: u64, text: &str) -> TranscriptEntry {
        TranscriptEntry {
            id: TranscriptEventId(id),
            parent: parent.map(TranscriptEventId),
            turn: Some(turn),
            input: SessionInput::Text(text.to_owned()),
            output: Vec::new(),
            agent_events: vec![SessionEvent::StepStarted(turn as usize)],
        }
    }

    #[test]
    fn sparse_catalog_lineage_uses_absolute_event_ids() {
        let first = text_entry(1, None, 1, "first");
        let third = text_entry(3, Some(1), 2, "fork");
        let transcript = SessionTranscript {
            catalog: BTreeMap::from([(first.id, first), (third.id, third)]),
            pending: Vec::new(),
            persisted_event_count: 3,
            branches: BTreeMap::from([
                ("main".to_owned(), Some(TranscriptEventId(2))),
                ("fork".to_owned(), Some(TranscriptEventId(3))),
            ]),
            active_branch: "fork".to_owned(),
        };

        transcript.validate().expect("sparse active lineage");
        assert!(transcript.event(TranscriptEventId(2)).is_none());
        assert_eq!(
            transcript.lineage(transcript.active_head()),
            vec![TranscriptEventId(1), TranscriptEventId(3)]
        );
        assert_eq!(transcript.next_turn(), 3);
    }

    #[test]
    fn committed_pending_events_move_into_the_sparse_catalog() {
        let first = text_entry(1, None, 1, "first");
        let mut transcript = SessionTranscript {
            catalog: BTreeMap::from([(first.id, first)]),
            pending: Vec::new(),
            persisted_event_count: 3,
            branches: BTreeMap::from([
                ("main".to_owned(), Some(TranscriptEventId(1))),
                ("other".to_owned(), Some(TranscriptEventId(3))),
            ]),
            active_branch: "main".to_owned(),
        };

        let id = transcript.append(
            SessionInput::Text("next".to_owned()),
            Vec::new(),
            vec![SessionEvent::StepStarted(2)],
            Some(2),
        );

        assert_eq!(id, TranscriptEventId(4));
        assert_eq!(transcript.pending().len(), 1);
        transcript.commit_pending();
        assert!(transcript.pending().is_empty());
        assert!(transcript.event(id).unwrap().agent_events.is_empty());
        transcript.validate().expect("committed transcript");
    }

    #[test]
    fn append_uses_the_persisted_index_high_water_mark() {
        let first = text_entry(1, None, 1, "first");
        let third = text_entry(3, Some(1), 2, "fork");
        let mut transcript = SessionTranscript {
            catalog: BTreeMap::from([(first.id, first), (third.id, third)]),
            pending: Vec::new(),
            persisted_event_count: 10,
            branches: BTreeMap::from([("fork".to_owned(), Some(TranscriptEventId(3)))]),
            active_branch: "fork".to_owned(),
        };

        let id = transcript.append(
            SessionInput::Text("after orphaned events".to_owned()),
            Vec::new(),
            Vec::new(),
            Some(3),
        );

        assert_eq!(id, TranscriptEventId(11));
        transcript.validate().expect("high-water transcript");
    }
}
