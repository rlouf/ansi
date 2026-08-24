//! Records the branchable interactive log independently of terminal handling.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::runtime::agent::UserShellInvocation;
use crate::runtime::session::SessionEvent;

use crate::session::SessionError;
use crate::session::output::RecordedOutput;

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
    pub(crate) events: Vec<TranscriptEntry>,
    pub(crate) event_offset: usize,
    pub(crate) branches: BTreeMap<String, Option<TranscriptEventId>>,
    pub(crate) active_branch: String,
}

impl SessionTranscript {
    pub(crate) fn new() -> Self {
        Self {
            events: Vec::new(),
            event_offset: 0,
            branches: BTreeMap::from([("main".to_owned(), None)]),
            active_branch: "main".to_owned(),
        }
    }

    pub(crate) fn active_head(&self) -> Option<TranscriptEventId> {
        self.branches.get(&self.active_branch).copied().flatten()
    }

    pub(crate) fn event(&self, id: TranscriptEventId) -> Option<&TranscriptEntry> {
        let index = usize::try_from(id.0)
            .ok()?
            .checked_sub(1)?
            .checked_sub(self.event_offset)?;
        self.events.get(index)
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
    ) {
        let parent = self.active_head();
        let id = self
            .event_offset
            .saturating_add(self.events.len())
            .saturating_add(1) as u64;
        let id = TranscriptEventId(id);
        self.events.push(TranscriptEntry {
            id,
            parent,
            turn,
            input,
            output,
            agent_events,
        });
        self.branches.insert(self.active_branch.clone(), Some(id));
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
        for (index, event) in self.events.iter().enumerate() {
            let expected_id = self.event_offset.saturating_add(index).saturating_add(1) as u64;
            let expected_id = TranscriptEventId(expected_id);
            if event.id != expected_id {
                return Err(session_error(
                    "session event identifiers are not contiguous",
                ));
            }
            if let Some(parent) = event.parent {
                if parent >= event.id {
                    return Err(session_error("session event parent is not an ancestor"));
                }
                let is_catalog_event = match usize::try_from(parent.0) {
                    Ok(position) => position <= self.event_offset,
                    Err(_error) => false,
                };
                if !is_catalog_event && self.event(parent).is_none() {
                    return Err(session_error("session event parent does not exist"));
                }
            }
            if let Some(turn) = event.turn
                && turn != self.next_turn_at(event.parent)
            {
                return Err(session_error("session event turn number is inconsistent"));
            }
        }
        for (name, head) in &self.branches {
            if name.trim().is_empty() {
                return Err(session_error("session branch name cannot be empty"));
            }
            let Some(head) = head else {
                continue;
            };
            let is_catalog_event = match usize::try_from(head.0) {
                Ok(position) => position <= self.event_offset,
                Err(_error) => false,
            };
            if !is_catalog_event && self.event(*head).is_none() {
                return Err(session_error("session branch head does not exist"));
            }
        }
        Ok(())
    }
}

fn session_error(message: impl Into<String>) -> SessionError {
    SessionError::new(message)
}
