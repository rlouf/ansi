//! The sessions an interactive host can see and move between: the
//! workspace's list from the runtime's index, resuming the newest, naming,
//! forking at a turn, resolving a selector, and recovering what a crash
//! left open.

use super::*;

impl InteractiveHost {
    /// Switches to the most recently active session in this workspace.
    ///
    /// Returns the session when one exists; a workspace without sessions is
    /// left on the fresh session.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the journal cannot be read.
    pub fn resume_latest(&mut self) -> Result<Option<String>, InterpreterError> {
        let mut latest: Option<(u64, String)> = None;
        for entry in self.workspace_index()? {
            if entry.id == self.session && entry.preview.is_none() {
                continue;
            }
            let newer = match &latest {
                Some((best, _session)) => entry.latest_cursor > *best,
                None => true,
            };
            if newer {
                latest = Some((entry.latest_cursor, entry.id));
            }
        }
        let Some((_cursor, session)) = latest else {
            return Ok(None);
        };
        self.session = session.clone();
        self.name = self.current_name()?;
        self.recover_interrupted_calls()?;
        Ok(Some(session))
    }

    /// Returns the current session's name from the journal.
    pub(super) fn current_name(&self) -> Result<Option<String>, InterpreterError> {
        let session = self.session.clone();
        self.project(move |projection| Ok(projection.session_names()?.remove(&session)))
    }

    /// Names or unnames the current session. The runtime refuses a name
    /// another session carries, whichever client asks first.
    pub(super) fn rename(&mut self, name: Option<&str>) -> Result<(), InterpreterError> {
        let name = match name {
            Some(name) => Some(validate_session_name(name)?),
            None => None,
        };
        self.backend
            .rename(&self.session, name.as_deref())
            .map_err(|error| SessionError::invalid(error.to_string()))?;
        self.name = name;
        Ok(())
    }

    /// Returns this session's turns: its queue items in the order they were queued.
    pub(super) fn turns(&self, session: &str) -> Result<Vec<QueueItem>, InterpreterError> {
        let session = session.to_owned();
        self.project(move |projection| projection.turns(&session))
    }

    pub(super) fn selected_turn(&self, number: u64) -> Result<Option<QueueItem>, InterpreterError> {
        let session = self.session.clone();
        self.project(move |projection| projection.turn(&session, number))
    }

    /// The sessions of this workspace, from the runtime's index in one read.
    pub(super) fn workspace_index(
        &self,
    ) -> Result<Vec<crate::host::SessionIndexEntry>, InterpreterError> {
        let mut entries = self.backend.session_index()?;
        entries.retain(|entry| self.belongs_to_workspace(entry));
        Ok(entries)
    }

    pub(super) fn sessions(&self) -> Result<Vec<InterpreterSessionSummary>, InterpreterError> {
        let mut sessions = Vec::new();
        for entry in self.workspace_index()? {
            sessions.push(InterpreterSessionSummary {
                current: entry.id == self.session,
                id: entry.id,
                name: entry.name,
                preview: entry.preview,
            });
        }
        if !sessions.iter().any(|summary| summary.current) {
            sessions.push(InterpreterSessionSummary {
                id: self.session.clone(),
                name: self.name.clone(),
                preview: None,
                current: true,
            });
        }
        Ok(sessions)
    }

    /// Whether an indexed session is this workspace's: it pinned the
    /// revision this host runs, or its workspace is this one.
    pub(super) fn belongs_to_workspace(&self, entry: &crate::host::SessionIndexEntry) -> bool {
        entry.revision_id.as_deref() == Some(self.revision.revision_id())
            || entry.workspace.as_deref() == Some(self.workspace.as_path())
    }

    pub(super) fn resolve_session(&self, selector: &str) -> Result<String, InterpreterError> {
        let selector = selector.trim();
        if selector.is_empty() {
            return Err(SessionError::invalid("session id cannot be empty").into());
        }
        let sessions = self.sessions()?;
        let mut named = Vec::new();
        let mut prefixed = Vec::new();
        for summary in sessions {
            if summary.id == selector {
                return Ok(summary.id);
            }
            if summary.name.as_deref() == Some(selector) {
                named.push(summary.id.clone());
            }
            if summary.id.starts_with(selector) {
                prefixed.push(summary.id);
            }
        }
        let matches = if named.is_empty() { prefixed } else { named };
        match matches.as_slice() {
            [session] => Ok(session.clone()),
            [] => Err(SessionError::not_found(format!(
                "session {selector} does not exist in this workspace"
            ))
            .into()),
            _several => {
                Err(SessionError::invalid(format!("session {selector} is ambiguous")).into())
            }
        }
    }

    pub(super) fn fork(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        if self.selected_turn(number)?.is_none() {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(InterpreterOutcome::Continue);
        }
        let fork = self.backend.fork(&self.session, number)?;
        self.session = fork.clone();
        self.name = None;
        Ok(InterpreterOutcome::SessionChanged(fork))
    }

    pub(super) fn emit_inspection(
        &self,
        inspection: InterpreterInspection,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        emit(InterpreterEvent::Inspection(inspection));
        Ok(())
    }

    /// Marks tool calls the previous process accepted but never finished.
    ///
    /// A crash between a tool call and its result leaves the call without a
    /// result event. The result is recorded as interrupted, the model sees it
    /// on the next turn, and the person is told. Nothing is re-run.
    pub(super) fn recover_interrupted_calls(&mut self) -> Result<(), InterpreterError> {
        for name in self.backend.recover(&self.session)? {
            self.pending_notices.push(format!(
                "the previous session ended while {name} was running; its outcome is unknown and it was not re-run"
            ));
        }
        Ok(())
    }
}
