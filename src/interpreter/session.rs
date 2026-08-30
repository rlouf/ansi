use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::provider::model::ConversationModel;
use crate::runtime::agent::{AgentEnvironment, CodingAgent};
use crate::runtime::session::{RuntimeCheckpoint, SessionEvent};
use crate::session::SessionError;
use crate::session::output::RecordedOutput;
use crate::session::transcript::{SessionInput, SessionTranscript, TranscriptEventId};
use crate::store::session::{ContentSessionStore, resolve_session};

use super::{InterpreterError, InterpreterSessionSummary};

type SessionFactory<M, T> = dyn FnMut() -> Result<CodingAgent<M, T>, String>;
static SESSION_NONCE: AtomicU64 = AtomicU64::new(0);

pub(super) enum SessionStoreSelection {
    Active,
    Named(String),
}

pub(super) enum SessionRecording {
    Numbered,
    Transient,
}

pub(super) enum SessionSwitch {
    Rejected(String),
    Unchanged(String),
    Changed { id: String, display_name: String },
}

enum SessionResolution {
    Found(String),
    Rejected(String),
}

pub(super) struct SessionCoordinator<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    transcript: SessionTranscript,
    factory: Option<Box<SessionFactory<M, T>>>,
    store: Option<ContentSessionStore>,
    pending_store: Option<PathBuf>,
    pending_name: Option<String>,
    reserved_event: Option<TranscriptEventId>,
}

impl<M, T> SessionCoordinator<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    pub(super) fn new() -> Self {
        Self {
            transcript: SessionTranscript::new(),
            factory: None,
            store: None,
            pending_store: None,
            pending_name: None,
            reserved_event: None,
        }
    }

    pub(super) fn set_factory(
        &mut self,
        factory: impl FnMut() -> Result<CodingAgent<M, T>, String> + 'static,
    ) {
        self.factory = Some(Box::new(factory));
    }

    pub(super) fn configure_fresh_store(&mut self, path: PathBuf, name: Option<String>) {
        let session = fresh_session_name();
        self.transcript = SessionTranscript::new();
        self.transcript.branches.clear();
        self.transcript.branches.insert(session.clone(), None);
        self.transcript.active_branch = session;
        self.store = None;
        self.pending_store = Some(path);
        self.pending_name = name;
        self.reserved_event = None;
    }

    pub(super) fn open_store(
        &mut self,
        agent: &mut CodingAgent<M, T>,
        path: PathBuf,
        selection: SessionStoreSelection,
    ) -> Result<(), InterpreterError> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            SessionError::new(format!(
                "could not create session-store directory {}: {error}",
                parent.display()
            ))
        })?;
        let (mut store, mut transcript) = match selection {
            SessionStoreSelection::Active => {
                ContentSessionStore::open(&path, agent.workspace_root())?
            }
            SessionStoreSelection::Named(session) => {
                if session.trim().is_empty() {
                    return Err(session_error("session id cannot be empty"));
                }
                if !path.exists() {
                    return Err(session_error(format!(
                        "session {session} does not exist in this workspace"
                    )));
                }
                ContentSessionStore::open_named(&path, agent.workspace_root(), &session)?
            }
        };
        let recovered = store.recover_abandoned_write(&transcript.active_branch)?;
        if transcript.active_head().is_some() {
            restore_persisted_agent(agent, &store, transcript.active_head())?;
        }
        transcript.clear_catalog_agent_events();
        if let Some(recovered) = recovered {
            if recovered.session != transcript.active_branch {
                return Err(session_error(
                    "recovered session does not match the selected branch",
                ));
            }
            let cursor = agent.session_event_cursor();
            if recovered.base_cursor != cursor {
                return Err(session_error(
                    "runtime checkpoint cursor does not match the persisted session",
                ));
            }
            agent.apply_session_events(&recovered.events)?;
            agent.recover_interrupted_turn()?;
            let events = agent.session_events_since(cursor)?;
            transcript.append_reserved(
                recovered.event_id,
                recovered.input,
                vec![RecordedOutput::Status(
                    "recovered an interrupted session operation".to_owned(),
                )],
                events,
                recovered.turn,
            );
            store.persist(&transcript)?;
            transcript.commit_pending();
            agent.release_session_events(agent.session_event_cursor())?;
        }
        self.transcript = transcript;
        self.store = Some(store);
        self.pending_store = None;
        self.pending_name = None;
        self.reserved_event = None;
        Ok(())
    }

    pub(super) fn attach_pending(
        &mut self,
        agent: &CodingAgent<M, T>,
    ) -> Result<(), InterpreterError> {
        let Some(path) = self.pending_store.as_ref() else {
            return Ok(());
        };
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            SessionError::new(format!(
                "could not create session-store directory {}: {error}",
                parent.display()
            ))
        })?;
        let session = self.transcript.active_branch.clone();
        let (store, transcript) = ContentSessionStore::open_fresh_named(
            path,
            agent.workspace_root(),
            &session,
            self.pending_name.as_deref(),
        )?;
        self.transcript = transcript;
        self.store = Some(store);
        self.pending_store = None;
        Ok(())
    }

    pub(super) fn checkpoint(
        &mut self,
        checkpoint: &RuntimeCheckpoint,
    ) -> Result<(), InterpreterError> {
        let Some(store) = self.store.as_mut() else {
            return Ok(());
        };
        Ok(store.checkpoint(&self.transcript.active_branch, checkpoint)?)
    }

    pub(super) fn begin_write(
        &mut self,
        agent: &CodingAgent<M, T>,
        input: &SessionInput,
        recording: SessionRecording,
    ) -> Result<(), InterpreterError> {
        self.attach_pending(agent)?;
        let turn = match recording {
            SessionRecording::Numbered => Some(self.transcript.next_turn()),
            SessionRecording::Transient => None,
        };
        let Some(store) = self.store.as_mut() else {
            return Ok(());
        };
        let reservation =
            store.begin_write(&self.transcript.active_branch, Some(input.clone()), turn)?;
        self.transcript.persisted_event_count = reservation.event_high_water;
        let Some(event) = reservation.event else {
            return Err(session_error(
                "recorded session write did not reserve a transcript event",
            ));
        };
        self.reserved_event = Some(event);
        Ok(())
    }

    pub(super) fn checkpoint_current(
        &mut self,
        agent: &CodingAgent<M, T>,
    ) -> Result<(), InterpreterError> {
        let events = agent.session_events().to_vec();
        let base_cursor = agent
            .session_event_cursor()
            .checked_sub(events.len())
            .ok_or_else(|| session_error("session journal base cursor is invalid"))?;
        let checkpoint = RuntimeCheckpoint::new(base_cursor, events);
        self.checkpoint(&checkpoint)
    }

    pub(super) fn record(
        &mut self,
        agent: &mut CodingAgent<M, T>,
        cursor: usize,
        input: SessionInput,
        output: Vec<RecordedOutput>,
        recording: SessionRecording,
    ) -> Result<(), InterpreterError> {
        self.attach_pending(agent)?;
        let turn = match recording {
            SessionRecording::Numbered => Some(self.transcript.next_turn()),
            SessionRecording::Transient => None,
        };
        let events = agent.session_events_since(cursor)?;
        match self.reserved_event.take() {
            Some(event) => {
                self.transcript
                    .append_reserved(event, input, output, events, turn);
            }
            None => {
                self.transcript.append(input, output, events, turn);
            }
        }
        self.persist_and_release(agent)
    }

    pub(super) fn fork(
        &mut self,
        agent: &mut CodingAgent<M, T>,
        number: u64,
    ) -> Result<Option<String>, InterpreterError> {
        let Some(head) = self.transcript.event_at_active_turn(number) else {
            return Ok(None);
        };
        let name = self.next_fork_name(number);
        if let Some(store) = self.store.as_mut() {
            let reservation = store.begin_write(&name, None, None)?;
            self.transcript.persisted_event_count = reservation.event_high_water;
        }
        let mut replacement = self.new_agent()?;
        self.restore_agent(&mut replacement, Some(head))?;
        *agent = replacement;
        self.transcript.branches.insert(name.clone(), Some(head));
        self.transcript.active_branch = name.clone();
        self.persist_and_release(agent)?;
        Ok(Some(name))
    }

    pub(super) fn switch(
        &mut self,
        agent: &mut CodingAgent<M, T>,
        selector: &str,
    ) -> Result<SessionSwitch, InterpreterError> {
        if selector == self.transcript.active_branch {
            return Ok(SessionSwitch::Unchanged(self.display_name().to_owned()));
        }
        self.attach_pending(agent)?;
        let session = match self.resolve_selector(selector)? {
            SessionResolution::Found(session) => session,
            SessionResolution::Rejected(message) => {
                return Ok(SessionSwitch::Rejected(message));
            }
        };
        if session == self.transcript.active_branch {
            return Ok(SessionSwitch::Unchanged(self.display_name().to_owned()));
        }
        if let Some(store) = self.store.as_mut() {
            let reservation = store.begin_write(&session, None, None)?;
            self.transcript.persisted_event_count = reservation.event_high_water;
        }
        self.load_branch_transcript(session.clone())?;
        let Some(head) = self.transcript.branches.get(&session).copied() else {
            return Ok(SessionSwitch::Rejected(format!(
                "session {session} does not exist"
            )));
        };
        let mut replacement = self.new_agent()?;
        self.restore_agent(&mut replacement, head)?;
        self.transcript.clear_catalog_agent_events();
        *agent = replacement;
        self.transcript.active_branch = session.clone();
        let display_name = self.display_name().to_owned();
        self.persist_and_release(agent)?;
        Ok(SessionSwitch::Changed {
            id: session,
            display_name,
        })
    }

    pub(super) fn sessions(&self) -> Result<Vec<InterpreterSessionSummary>, InterpreterError> {
        let Some(store) = self.store.as_ref() else {
            let mut sessions = Vec::new();
            for name in self.transcript.branches.keys() {
                sessions.push(InterpreterSessionSummary {
                    id: name.clone(),
                    name: None,
                    preview: None,
                    current: name == &self.transcript.active_branch,
                });
            }
            return Ok(sessions);
        };
        let summaries = store.summaries(&self.transcript)?;
        let mut sessions = Vec::new();
        for summary in summaries {
            let current = summary.id == self.transcript.active_branch;
            sessions.push(InterpreterSessionSummary {
                id: summary.id,
                name: summary.name,
                preview: summary.preview,
                current,
            });
        }
        Ok(sessions)
    }

    pub(super) fn transcript(&self) -> &SessionTranscript {
        &self.transcript
    }

    pub(super) fn entry_events(
        &self,
        id: TranscriptEventId,
    ) -> Result<Vec<SessionEvent>, InterpreterError> {
        let Some(entry) = self.transcript.event(id) else {
            return Err(session_error("session lineage references a missing event"));
        };
        if !entry.agent_events.is_empty() {
            return Ok(entry.agent_events.clone());
        }
        let Some(store) = self.store.as_ref() else {
            return Ok(Vec::new());
        };
        Ok(store.load_entry_events(id)?)
    }

    pub(super) fn next_turn(&self) -> u64 {
        self.transcript.next_turn()
    }

    pub(super) fn name(&self) -> &str {
        &self.transcript.active_branch
    }

    pub(super) fn display_name(&self) -> &str {
        if let Some(name) = self.pending_name.as_deref() {
            return name;
        }
        let Some(store) = self.store.as_ref() else {
            return &self.transcript.active_branch;
        };
        store
            .display_name(&self.transcript.active_branch)
            .unwrap_or(&self.transcript.active_branch)
    }

    fn resolve_selector(&self, query: &str) -> Result<SessionResolution, InterpreterError> {
        let Some(store) = self.store.as_ref() else {
            if self.transcript.branches.contains_key(query) {
                return Ok(SessionResolution::Found(query.to_owned()));
            }
            return Ok(SessionResolution::Rejected(format!(
                "session {query} does not exist"
            )));
        };
        let summaries = store.summaries(&self.transcript)?;
        let summary = match resolve_session(&summaries, query) {
            Ok(summary) => summary,
            Err(error) => return Ok(SessionResolution::Rejected(error.to_string())),
        };
        Ok(SessionResolution::Found(summary.id.clone()))
    }

    fn load_branch_transcript(&mut self, active_branch: String) -> Result<(), InterpreterError> {
        let Some(store) = self.store.as_mut() else {
            return Ok(());
        };
        let head = self
            .transcript
            .branches
            .get(&active_branch)
            .copied()
            .flatten();
        let Some(head) = head else {
            return Ok(());
        };
        if self.transcript.event(head).is_some() {
            return Ok(());
        }
        self.transcript = store.load_branch_log(active_branch)?;
        Ok(())
    }

    fn restore_agent(
        &self,
        agent: &mut CodingAgent<M, T>,
        head: Option<TranscriptEventId>,
    ) -> Result<(), InterpreterError> {
        let Some(store) = self.store.as_ref() else {
            return restore_ephemeral_agent(agent, &self.transcript, head);
        };
        restore_persisted_agent(agent, store, head)
    }

    fn new_agent(&mut self) -> Result<CodingAgent<M, T>, InterpreterError> {
        let Some(factory) = self.factory.as_mut() else {
            return Err(SessionError::new("session forking requires a session factory").into());
        };
        factory().map_err(|message| SessionError::new(message).into())
    }

    fn next_fork_name(&self, number: u64) -> String {
        let base = format!("fork-{number}");
        if !self.transcript.branches.contains_key(&base) {
            return base;
        }
        let mut suffix = 2_u64;
        loop {
            let candidate = format!("{base}-{suffix}");
            if !self.transcript.branches.contains_key(&candidate) {
                return candidate;
            }
            suffix = suffix.saturating_add(1);
        }
    }

    fn persist_and_release(
        &mut self,
        agent: &mut CodingAgent<M, T>,
    ) -> Result<(), InterpreterError> {
        let Some(store) = self.store.as_mut() else {
            return Ok(());
        };
        store.persist(&self.transcript)?;
        self.transcript.commit_pending();
        agent.release_session_events(agent.session_event_cursor())?;
        Ok(())
    }
}

fn restore_ephemeral_agent<M, T>(
    agent: &mut CodingAgent<M, T>,
    transcript: &SessionTranscript,
    head: Option<TranscriptEventId>,
) -> Result<(), InterpreterError>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    let lineage = transcript.lineage(head);
    for id in lineage {
        let Some(event) = transcript.event(id) else {
            return Err(session_error("session lineage references a missing event"));
        };
        agent.apply_session_events(&event.agent_events)?;
    }
    Ok(())
}

fn restore_persisted_agent<M, T>(
    agent: &mut CodingAgent<M, T>,
    store: &ContentSessionStore,
    head: Option<TranscriptEventId>,
) -> Result<(), InterpreterError>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    store.validate_projection_lineage(head)?;
    agent.release_session_events(agent.session_event_cursor())?;
    store.replay_projection_lineage(head, |facts| {
        agent.apply_persisted_projection_facts(facts)?;
        Ok(())
    })
}

fn fresh_session_name() -> String {
    let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos(),
        Err(_error) => 0,
    };
    let nonce = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let identity = format!("{nanos}:{}:{nonce}", std::process::id());
    let address = blake3::hash(identity.as_bytes()).to_hex();
    format!("session-{}", &address[..16])
}

fn session_error(message: impl Into<String>) -> InterpreterError {
    SessionError::new(message).into()
}
