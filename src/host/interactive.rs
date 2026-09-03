//! Runs interactive sessions on the dispatch-backed runtime, in this process.
//!
//! The REPL talks to a [`SessionHost`]; this is the host that needs no
//! server. It starts the runtime actor over the shared database with the
//! interactive agent, submits each user message as a session turn, follows
//! the run through the runtime's progress stream, and answers inspection
//! commands from the journal and the trace objects the runner stored. It
//! serves interactive sessions only: it never fires schedules and never
//! drains work another process is responsible for.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ansi_agent::{Observation, PromptEnvironment, PromptInput, ToolProfile, build_prompt};
use ansi_dispatch::{
    Attempt, AttemptStatus, CancellationIdentities, Dispatch, QueueItem, QueueItemId, RunId,
    RuntimeEventIdentity, SessionId, SessionMessageIdentities, SessionMessageRequest,
};
use ansi_journal::{DraftEvent, Event, EventFilter};
use ansi_manifest::{AgentSpec, parse_agent, parse_skill};
use ansi_substrate::{Domain, derive};
use chrono::Utc;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::host::timeline::{self, FORK_EVENT, SHELL_EVENT};
use crate::host::{ProjectRevision, ProjectRevisionStore, Runtime, host_model};
use crate::interpreter::{
    ActionSummary, CommandFinished, CommandOutputInspection, CommandTermination, ContextPreview,
    DetachedHost, InterpreterCommand, InterpreterError, InterpreterEvent, InterpreterHost,
    InterpreterInspection, InterpreterOutcome, InterpreterRequest, InterpreterSessionSummary,
    RecordedOutput, RequestInspection, SessionHost, ShellInput, SkillInspection, SkillSummary,
    StepBudget, TurnInspection, TurnOutcome, TurnSummary, UserShellInvocation,
    compact_command_result,
};
use crate::transcript::SessionError;

/// Names the built-in agent every plain `ansi` session runs.
pub const INTERACTIVE_AGENT: &str = "interactive";
const DEFAULT_INSTRUCTIONS: &str = "You are an expert coding assistant working inside ansi, an interactive session in the user's workspace. Use the tools to read, search, edit, and run things rather than guessing. Read a file before editing it. Keep working until the task is complete, then finish with a concise summary and the checks you ran.";
const MODEL_CALL_EVENT: &str = "zeta.model_call.completed";
const TOOL_STARTED_EVENT: &str = "zeta.tool_call.started";
const TOOL_COMPLETED_EVENT: &str = "zeta.tool_call.completed";
const TOOL_FAILED_EVENT: &str = "zeta.tool_call.failed";
const TURN_FAILED_EVENT: &str = "zeta.turn.failed";
const PROGRESS_POLL: Duration = Duration::from_millis(50);
const CAPTURE_LIMIT: usize = 12_000;
static SESSION_NONCE: AtomicU64 = AtomicU64::new(0);

/// Selects which agent an interactive session runs as.
#[derive(Clone, Debug)]
pub enum InteractiveAgent {
    /// The built-in agent, optionally with replaced instructions.
    BuiltIn {
        /// Replaces the default instructions when set.
        instructions: Option<String>,
    },
    /// An agent declared in the workspace's `agents` directory.
    Declared(String),
}

/// Configures one interactive host.
pub struct InteractiveConfig {
    /// The directory the session works in.
    pub workspace: PathBuf,
    /// The shared runtime database.
    pub database: PathBuf,
    /// The agent the session runs as.
    pub agent: InteractiveAgent,
    /// Resumes an existing session instead of starting a fresh one.
    pub session: Option<String>,
    /// Caps the model calls one turn may use.
    pub step_budget: StepBudget,
}

/// Runs interactive sessions on the runtime without a server.
pub struct InteractiveHost {
    runtime: Runtime,
    revision: ProjectRevision,
    revisions: ProjectRevisionStore,
    workspace: PathBuf,
    agent: AgentSpec,
    session: String,
    cancellation: Arc<AtomicBool>,
    host: Box<dyn InterpreterHost>,
    skills: Vec<SkillSummary>,
    pending_notices: Vec<String>,
    guard: Option<tempfile::TempDir>,
}

impl InteractiveHost {
    /// Starts the runtime for one workspace and opens or resumes a session.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the agent cannot be loaded, the
    /// runtime cannot start, or the requested session does not exist.
    pub fn open(config: InteractiveConfig) -> Result<Self, InterpreterError> {
        let InteractiveConfig {
            workspace,
            database,
            agent,
            session,
            step_budget,
        } = config;
        let workspace = fs::canonicalize(&workspace).map_err(|error| {
            session_error(format!(
                "cannot resolve workspace {}: {error}",
                workspace.display()
            ))
        })?;
        let skills = discover_skills(&workspace);
        let (revision, agent) = match agent {
            InteractiveAgent::BuiltIn { instructions } => {
                let spec = built_in_agent(instructions.as_deref(), &skills, step_budget)?;
                let mut agents = BTreeMap::new();
                agents.insert(spec.slug.clone(), spec.clone());
                let revision = ProjectRevision::from_agents(&workspace, agents)
                    .map_err(|error| session_error(error.to_string()))?;
                (revision, spec)
            }
            InteractiveAgent::Declared(slug) => {
                let revision = ProjectRevision::load(&workspace)
                    .map_err(|error| session_error(error.to_string()))?;
                let Some(spec) = revision.agent(&slug).cloned() else {
                    return Err(SessionError::not_found(format!(
                        "agent {slug} is not declared in {}",
                        workspace.join("agents").display()
                    ))
                    .into());
                };
                (revision, spec)
            }
        };
        let parent = database.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            session_error(format!(
                "cannot create runtime directory {}: {error}",
                parent.display()
            ))
        })?;
        let revisions = ProjectRevisionStore::new(parent.join("revisions"));
        let runtime = Runtime::start(&database, revision.clone())
            .map_err(|error| session_error(error.to_string()))?;
        let mut host = Self {
            runtime,
            revision,
            revisions,
            workspace,
            agent,
            session: String::new(),
            cancellation: Arc::new(AtomicBool::new(false)),
            host: Box::new(DetachedHost),
            skills,
            pending_notices: Vec::new(),
            guard: None,
        };
        match session {
            Some(selector) => {
                let session = host.resolve_session(&selector)?;
                host.session = session;
                host.recover_interrupted_calls()?;
            }
            None => host.session = fresh_session_id(),
        }
        Ok(host)
    }

    /// Replaces the terminal-facing host used for shells and diffs.
    #[must_use]
    pub fn with_host(mut self, host: impl InterpreterHost + 'static) -> Self {
        self.host = Box::new(host);
        self
    }

    /// Returns the workspace the session works in.
    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Returns the slug of the agent the session runs as.
    #[must_use]
    pub fn agent_slug(&self) -> &str {
        &self.agent.slug
    }

    /// Keeps a value alive for as long as the host, such as a temporary
    /// directory holding an ephemeral database.
    #[must_use]
    pub fn keep(mut self, guard: Option<tempfile::TempDir>) -> Self {
        self.guard = guard;
        self
    }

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
        for summary in self.sessions()? {
            if summary.id == self.session && summary.preview.is_none() {
                continue;
            }
            let session = summary.id.clone();
            let filter = EventFilter {
                session_id: Some(session.clone()),
                newest_first: true,
                limit: Some(1),
                ..EventFilter::default()
            };
            let cursor = self
                .query_events(filter)?
                .first()
                .and_then(|event| event.cursor)
                .unwrap_or(0);
            let newer = match &latest {
                Some((best, _session)) => cursor > *best,
                None => true,
            };
            if newer {
                latest = Some((cursor, session));
            }
        }
        let Some((_cursor, session)) = latest else {
            return Ok(None);
        };
        self.session = session.clone();
        self.recover_interrupted_calls()?;
        Ok(Some(session))
    }

    /// Stops the runtime actor.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the actor did not stop cleanly.
    pub fn shutdown(self) -> Result<(), InterpreterError> {
        self.runtime
            .shutdown()
            .map_err(|error| session_error(error.to_string()))
    }

    fn text(
        &mut self,
        text: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let turn = self.next_turn();
        let started = Instant::now();
        emit(InterpreterEvent::TurnStarted {
            turn,
            input: text.clone(),
        });
        self.cancellation.store(false, Ordering::SeqCst);
        let mut progress = self.runtime.subscribe_progress();
        let mut wake = self.runtime.subscribe();
        let run_id = format!("run-{}", Uuid::new_v4());
        let request = SessionMessageRequest::new(
            text,
            self.agent.slug.clone(),
            parse_id::<SessionId>(&self.session)?,
            self.revision.revision_id().to_owned(),
            parse_id::<RunId>(&run_id)?,
        );
        let now = now_ms()?;
        let identities = SessionMessageIdentities::new(
            runtime_identity(now)?,
            runtime_identity(now)?,
            runtime_identity(now)?,
        );
        let submitted = self
            .runtime
            .mutate(move |dispatch| dispatch.submit_session_message(&request, identities))
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        let queue_item_id = submitted.queue_item_id().clone();
        let mut streamed = false;
        let mut cancel_requested = false;
        let attempt = loop {
            if self.cancellation.load(Ordering::SeqCst) && !cancel_requested {
                cancel_requested = true;
                self.cancel_queue_item(&queue_item_id)?;
            }
            match progress.try_recv() {
                Ok(update) if update.queue_item_id == queue_item_id.as_str() => {
                    if let Observation::TextDelta { text: _ } = &update.observation {
                        streamed = true;
                    }
                    for event in progress_events(update.observation) {
                        emit(event);
                    }
                    continue;
                }
                Ok(_other_run) => continue,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_skipped)) => continue,
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {}
            }
            if let Some(attempt) = self.finished_attempt(&queue_item_id)? {
                break attempt;
            }
            let _epoch = *wake.borrow_and_update();
            std::thread::sleep(PROGRESS_POLL);
        };
        let run_id = attempt
            .run_id()
            .map(|run| run.as_str().to_owned())
            .unwrap_or_default();
        let events = self.run_events(&run_id)?;
        if !streamed {
            for event in &events {
                if event.event_type != MODEL_CALL_EVENT {
                    continue;
                }
                let content = event
                    .payload
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !content.is_empty() {
                    emit(InterpreterEvent::AssistantText(content.to_owned()));
                }
            }
        }
        let outcome = match attempt.status() {
            AttemptStatus::Completed => TurnOutcome::Succeeded,
            AttemptStatus::Cancelled => TurnOutcome::Cancelled,
            AttemptStatus::Failed => {
                emit(InterpreterEvent::Error(
                    attempt.error().unwrap_or("the turn failed").to_owned(),
                ));
                TurnOutcome::Failed
            }
            AttemptStatus::Running => TurnOutcome::Failed,
        };
        let mut steps = 0;
        for event in &events {
            if event.event_type == MODEL_CALL_EVENT {
                steps += 1;
            }
        }
        emit(InterpreterEvent::TurnFinished {
            turn,
            outcome,
            steps,
            elapsed_millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        self.cancellation.store(false, Ordering::SeqCst);
        Ok(InterpreterOutcome::Continue)
    }

    fn cancel_queue_item(&self, queue_item_id: &QueueItemId) -> Result<(), InterpreterError> {
        let item = queue_item_id.clone();
        let session = self.session.clone();
        let now = now_ms()?;
        let identities =
            CancellationIdentities::new(runtime_identity(now)?, runtime_identity(now)?);
        self.runtime
            .mutate(move |dispatch| {
                dispatch.cancel_queue_item(
                    &item,
                    Some(&session),
                    Some("cancelled by the user"),
                    identities,
                )
            })
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        self.runtime
            .cancel_active_run(queue_item_id)
            .map_err(|error| session_error(error.to_string()))?;
        Ok(())
    }

    fn finished_attempt(
        &self,
        queue_item_id: &QueueItemId,
    ) -> Result<Option<Attempt>, InterpreterError> {
        let queue_item_id = queue_item_id.clone();
        let attempts = self
            .runtime
            .query(|dispatch| dispatch.list_attempts())
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        let mut latest: Option<Attempt> = None;
        for attempt in attempts {
            if attempt.queue_item_id() != &queue_item_id {
                continue;
            }
            let newer = match &latest {
                Some(previous) => attempt.attempt_number() >= previous.attempt_number(),
                None => true,
            };
            if newer {
                latest = Some(attempt);
            }
        }
        let Some(attempt) = latest else {
            return Ok(None);
        };
        match attempt.status() {
            AttemptStatus::Running => Ok(None),
            AttemptStatus::Completed | AttemptStatus::Failed | AttemptStatus::Cancelled => {
                Ok(Some(attempt))
            }
        }
    }

    fn run_events(&self, run_id: &str) -> Result<Vec<Event>, InterpreterError> {
        let filter = EventFilter {
            run_id: Some(run_id.to_owned()),
            ..EventFilter::default()
        };
        self.query_events(filter)
    }

    fn session_events(&self, session: &str) -> Result<Vec<Event>, InterpreterError> {
        let filter = EventFilter {
            session_id: Some(session.to_owned()),
            ..EventFilter::default()
        };
        self.query_events(filter)
    }

    fn query_events(&self, filter: EventFilter) -> Result<Vec<Event>, InterpreterError> {
        self.runtime
            .query(move |dispatch| dispatch.list_events(&filter))
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))
    }

    fn append_event(&self, event: Event) -> Result<(), InterpreterError> {
        self.runtime
            .mutate(move |dispatch| dispatch.append_trusted_event(event))
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        Ok(())
    }

    /// Returns this session's turns: its queue items in the order they were queued.
    fn turns(&self, session: &str) -> Result<Vec<QueueItem>, InterpreterError> {
        let session = session.to_owned();
        let mut items = self
            .runtime
            .query(|dispatch| dispatch.list_queue_items())
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        items.retain(|item| item.session_id().map(SessionId::as_str) == Some(session.as_str()));
        items.sort_by_key(QueueItem::input_cursor);
        Ok(items)
    }

    fn turn_input(&self, item: &QueueItem) -> Result<String, InterpreterError> {
        let event_id = item.event_id().to_owned();
        let event = self
            .runtime
            .query(move |dispatch| dispatch.get_event(&event_id))
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        Ok(event
            .and_then(|event| {
                event
                    .payload
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default())
    }

    fn turn_run(&self, item: &QueueItem) -> Result<Option<String>, InterpreterError> {
        let queue_item_id = item.id().clone();
        let attempts = self
            .runtime
            .query(|dispatch| dispatch.list_attempts())
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        let mut run = None;
        for attempt in attempts {
            if attempt.queue_item_id() == &queue_item_id {
                run = attempt.run_id().map(|run_id| run_id.as_str().to_owned());
            }
        }
        Ok(run)
    }

    fn selected_turn(&self, number: u64) -> Result<Option<QueueItem>, InterpreterError> {
        let turns = self.turns(&self.session)?;
        let index = usize::try_from(number.saturating_sub(1)).unwrap_or(usize::MAX);
        if number == 0 {
            return Ok(None);
        }
        Ok(turns.into_iter().nth(index))
    }

    fn history(&self) -> Result<Vec<TurnSummary>, InterpreterError> {
        let mut summaries = Vec::new();
        for (index, item) in self.turns(&self.session)?.iter().enumerate() {
            summaries.push(TurnSummary {
                turn: u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1),
                input: self.turn_input(item)?,
            });
        }
        Ok(summaries)
    }

    fn show(
        &self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let Some(item) = self.selected_turn(number)? else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        let input = self.turn_input(&item)?;
        let mut output = Vec::new();
        if let Some(run) = self.turn_run(&item)? {
            for event in self.run_events(&run)? {
                output.extend(recorded_output(&event));
            }
        }
        self.emit_inspection(
            InterpreterInspection::Turn(Box::new(TurnInspection {
                turn: number,
                input,
                output,
            })),
            emit,
        )
    }

    fn output(
        &self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let Some(item) = self.selected_turn(number)? else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        let mut commands = Vec::new();
        if let Some(run) = self.turn_run(&item)? {
            for event in self.run_events(&run)? {
                if let Some(command) = command_finished(&event) {
                    commands.push(command);
                }
            }
        }
        self.emit_inspection(
            InterpreterInspection::CommandOutput(Box::new(CommandOutputInspection {
                turn: number,
                commands,
            })),
            emit,
        )
    }

    fn request(
        &self,
        turn: Option<u64>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<Option<RequestInspection>, InterpreterError> {
        let number = match turn {
            Some(number) => number,
            None => self.next_turn().saturating_sub(1),
        };
        let Some(item) = self.selected_turn(number)? else {
            emit(InterpreterEvent::Error(match turn {
                Some(turn) => format!("turn {turn} has no model request"),
                None => "no model request has been sent".to_owned(),
            }));
            return Ok(None);
        };
        let Some(run) = self.turn_run(&item)? else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} has no model request"
            )));
            return Ok(None);
        };
        let mut model_calls = Vec::new();
        for event in self.run_events(&run)? {
            if event.event_type == MODEL_CALL_EVENT {
                model_calls.push(event);
            }
        }
        let Some(last) = model_calls.last() else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} has no model request"
            )));
            return Ok(None);
        };
        let Some(prompt_object_id) = last.payload.get("prompt_object_id").and_then(Value::as_str)
        else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} has no retained prompt"
            )));
            return Ok(None);
        };
        let prompt_object_id = prompt_object_id.to_owned();
        let objects = self
            .runtime
            .query(move |dispatch| load_prompt(dispatch, &prompt_object_id))
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        let Some((prompt, components)) = objects else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} has no retained prompt"
            )));
            return Ok(None);
        };
        let model = host_model::resolve(self.agent.model.as_ref(), &self.workspace, &self.session)
            .map(|resolved| resolved.selection)
            .ok();
        let mut system_prompt = String::new();
        let mut messages = Vec::new();
        let mut tools = Vec::new();
        for component in components {
            if component.kind == "system_prompt" {
                system_prompt = component
                    .data
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
            }
            if component.kind == "tool_descriptor_set" {
                tools = component
                    .data
                    .get("tools")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
            if let Some(message) = component.data.get("message") {
                messages.push(message.clone());
            }
        }
        Ok(Some(RequestInspection {
            turn: number,
            index: model_calls.len(),
            provider: model
                .as_ref()
                .map(|model| model.api.clone())
                .unwrap_or_default(),
            model: model.map(|model| model.name).unwrap_or_default(),
            system_prompt,
            messages,
            tools,
            payload: Value::Null,
            payload_address: prompt
                .data
                .get("payload_address")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }))
    }

    fn context(&self) -> Result<ContextPreview, InterpreterError> {
        let session = self.session.clone();
        let timeline = self
            .runtime
            .query(move |dispatch| timeline::session_timeline(dispatch, &session, Some(u64::MAX)))
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        let tool_profile =
            host_model::resolve(self.agent.model.as_ref(), &self.workspace, &self.session)
                .map(|resolved| resolved.selection.tool_profile)
                .unwrap_or(ToolProfile::Native);
        let mut tools = Vec::new();
        for capability in tool_profile.resolve(&ansi_agent::native_capabilities()) {
            tools.push(json!({
                "type": "function",
                "function": {
                    "name": capability.model_name,
                    "description": capability.model_description,
                    "parameters": capability.model_input_schema,
                },
            }));
        }
        let input = PromptInput {
            timeline,
            system: Some(self.agent.instructions.clone()),
            tools,
            ..PromptInput::default()
        };
        let environment = PromptEnvironment {
            working_directory: self.workspace.display().to_string(),
            calendar_date: Utc::now().date_naive().to_string(),
        };
        let prompt =
            build_prompt(&input, &environment).map_err(|error| session_error(error.to_string()))?;
        let mut messages = Vec::new();
        let mut characters = 0;
        let mut system_prompt = String::new();
        for message in prompt.model_input.messages {
            characters += Value::Object(message.clone()).to_string().chars().count();
            if message.get("role").and_then(Value::as_str) == Some("system") {
                system_prompt = message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                continue;
            }
            messages.push(Value::Object(message));
        }
        Ok(ContextPreview {
            system_prompt,
            messages,
            tools: prompt.model_input.tools,
            estimated_input_tokens: characters.div_ceil(4),
        })
    }

    fn sessions(&self) -> Result<Vec<InterpreterSessionSummary>, InterpreterError> {
        let items = self
            .runtime
            .query(|dispatch| dispatch.list_queue_items())
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        let mut first_items: BTreeMap<String, QueueItem> = BTreeMap::new();
        for item in items {
            let Some(session) = item.session_id() else {
                continue;
            };
            let replace = match first_items.get(session.as_str()) {
                Some(existing) => item.input_cursor() < existing.input_cursor(),
                None => true,
            };
            if replace {
                first_items.insert(session.as_str().to_owned(), item);
            }
        }
        let mut sessions = Vec::new();
        for (session, item) in first_items {
            if !self.belongs_to_workspace(&item)? {
                continue;
            }
            sessions.push(InterpreterSessionSummary {
                id: session.clone(),
                name: None,
                preview: Some(self.turn_input(&item)?),
                current: session == self.session,
            });
        }
        if !sessions.iter().any(|summary| summary.current) {
            sessions.push(InterpreterSessionSummary {
                id: self.session.clone(),
                name: None,
                preview: None,
                current: true,
            });
        }
        Ok(sessions)
    }

    fn belongs_to_workspace(&self, item: &QueueItem) -> Result<bool, InterpreterError> {
        let Some(revision_id) = item.project_revision() else {
            return Ok(false);
        };
        if revision_id == self.revision.revision_id() {
            return Ok(true);
        }
        let revision = self
            .revisions
            .load(revision_id)
            .map_err(|error| session_error(error.to_string()))?;
        Ok(revision.is_some_and(|revision| revision.project_root() == self.workspace))
    }

    fn resolve_session(&self, selector: &str) -> Result<String, InterpreterError> {
        let selector = selector.trim();
        if selector.is_empty() {
            return Err(SessionError::invalid("session id cannot be empty").into());
        }
        let mut matches = Vec::new();
        for summary in self.sessions()? {
            if summary.id == selector {
                return Ok(summary.id);
            }
            if summary.id.starts_with(selector) {
                matches.push(summary.id);
            }
        }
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

    fn switch(&mut self, selector: &str) -> Result<InterpreterOutcome, InterpreterError> {
        let session = self.resolve_session(selector)?;
        if session == self.session {
            return Ok(InterpreterOutcome::Continue);
        }
        self.session = session.clone();
        self.recover_interrupted_calls()?;
        Ok(InterpreterOutcome::SessionChanged(session))
    }

    fn fork(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let Some(item) = self.selected_turn(number)? else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(InterpreterOutcome::Continue);
        };
        let mut parent_cursor = 0;
        if let Some(run) = self.turn_run(&item)? {
            for event in self.run_events(&run)? {
                parent_cursor = parent_cursor.max(event.cursor.unwrap_or(0));
            }
        }
        if let Some(event) = self.event(item.event_id())? {
            parent_cursor = parent_cursor.max(event.cursor.unwrap_or(0));
        }
        let fork = fresh_session_id();
        let event = Event::from_draft(
            &format!("fork_{}", Uuid::new_v4()),
            now_ms()?,
            DraftEvent {
                event_type: FORK_EVENT.to_owned(),
                source: "user".to_owned(),
                payload: json!({
                    "parent_session": self.session,
                    "parent_cursor": parent_cursor,
                    "turn": number,
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
                idempotency_key: None,
                caused_by: Some(item.event_id().to_owned()),
                session_id: Some(fork.clone()),
                run_id: None,
                turn_id: None,
            },
        );
        self.append_event(event)?;
        self.session = fork.clone();
        Ok(InterpreterOutcome::SessionChanged(fork))
    }

    fn event(&self, id: &str) -> Result<Option<Event>, InterpreterError> {
        let id = id.to_owned();
        self.runtime
            .query(move |dispatch| dispatch.get_event(&id))
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))
    }

    fn shell(
        &mut self,
        input: ShellInput,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        match input {
            ShellInput::Inherited(invocation) => {
                let status = self.host.run_shell(&invocation, &self.workspace)?;
                let process = match &invocation {
                    UserShellInvocation::Interactive => "shell".to_owned(),
                    UserShellInvocation::Command(command) => command.clone(),
                };
                if let Some(message) = status.failure_message(&process) {
                    emit(InterpreterEvent::Error(message));
                }
            }
            ShellInput::Captured(command) => {
                emit(InterpreterEvent::ShellCommand(command.clone()));
                let finished = run_captured(&command, &self.workspace);
                emit(InterpreterEvent::CommandResult(compact_command_result(
                    &finished,
                )));
                let event = Event::from_draft(
                    &format!("shell_{}", Uuid::new_v4()),
                    now_ms()?,
                    DraftEvent {
                        event_type: SHELL_EVENT.to_owned(),
                        source: "user".to_owned(),
                        payload: shell_payload(&finished),
                        idempotency_key: None,
                        caused_by: None,
                        session_id: Some(self.session.clone()),
                        run_id: None,
                        turn_id: None,
                    },
                );
                self.append_event(event)?;
            }
        }
        Ok(InterpreterOutcome::Continue)
    }

    fn diff(
        &mut self,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        if !self.host.can_show_workspace_diff() {
            emit(InterpreterEvent::Notice(
                "the workspace diff needs a terminal".to_owned(),
            ));
            return Ok(InterpreterOutcome::Continue);
        }
        let status = self.host.show_workspace_diff(&self.workspace)?;
        if let Some(message) = status.failure_message("git diff") {
            emit(InterpreterEvent::Error(message));
        }
        Ok(InterpreterOutcome::Continue)
    }

    fn emit_inspection(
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
    fn recover_interrupted_calls(&mut self) -> Result<(), InterpreterError> {
        let events = self.session_events(&self.session)?;
        let mut started: BTreeMap<String, Event> = BTreeMap::new();
        for event in &events {
            let Some(call_id) = event.payload.get("tool_call_id").and_then(Value::as_str) else {
                continue;
            };
            if event.event_type == TOOL_STARTED_EVENT {
                started.insert(call_id.to_owned(), event.clone());
            }
            if event.event_type == TOOL_COMPLETED_EVENT || event.event_type == TOOL_FAILED_EVENT {
                started.remove(call_id);
            }
        }
        if started.is_empty() {
            return Ok(());
        }
        let session_active = self.session_is_running()?;
        if session_active {
            return Ok(());
        }
        for (call_id, call) in started {
            let name = call
                .payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let event = Event::from_draft(
                &format!("interrupted_{}", Uuid::new_v4()),
                now_ms()?,
                DraftEvent {
                    event_type: TOOL_FAILED_EVENT.to_owned(),
                    source: "ansi".to_owned(),
                    payload: json!({
                        "tool_call_id": call_id,
                        "name": name,
                        "status": "interrupted",
                        "result": {
                            "ok": false,
                            "error": {
                                "code": "interrupted",
                                "message": "the session ended before this call returned; its outcome is unknown",
                            },
                        },
                        "_timeline_type": "tool_result",
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                    idempotency_key: None,
                    caused_by: Some(call.id.clone()),
                    session_id: call.session_id.clone(),
                    run_id: call.run_id.clone(),
                    turn_id: call.turn_id.clone(),
                },
            );
            self.append_event(event)?;
            self.pending_notices.push(format!(
                "the previous session ended while {name} was running; its outcome is unknown and it was not re-run"
            ));
        }
        Ok(())
    }

    fn session_is_running(&self) -> Result<bool, InterpreterError> {
        let session = parse_id::<SessionId>(&self.session)?;
        let status = self
            .runtime
            .query(move |dispatch| dispatch.session_status(&session))
            .map_err(|error| session_error(error.to_string()))?;
        match status {
            Ok(session) => Ok(session.active_run_id().is_some()),
            Err(_absent) => Ok(false),
        }
    }
}

impl SessionHost for InteractiveHost {
    fn submit(
        &mut self,
        request: InterpreterRequest,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        for notice in std::mem::take(&mut self.pending_notices) {
            emit(InterpreterEvent::Notice(notice));
        }
        match request {
            InterpreterRequest::Text(text) => self.text(text, emit),
            InterpreterRequest::Shell(input) => self.shell(input, emit),
            InterpreterRequest::Command(command) => match command {
                InterpreterCommand::History => {
                    let history = self.history()?;
                    self.emit_inspection(InterpreterInspection::History(history), emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Show(number) => {
                    self.show(number, emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Output(number) => {
                    self.output(number, emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Fork(number) => self.fork(number, emit),
                InterpreterCommand::Sessions => {
                    let sessions = self.sessions()?;
                    self.emit_inspection(InterpreterInspection::Sessions(sessions), emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Switch(selector) => match self.switch(&selector) {
                    Ok(outcome) => Ok(outcome),
                    Err(InterpreterError::Session(error)) => {
                        emit(InterpreterEvent::Error(error.to_string()));
                        Ok(InterpreterOutcome::Continue)
                    }
                    Err(error) => Err(error),
                },
                InterpreterCommand::Context => {
                    let preview = self.context()?;
                    self.emit_inspection(InterpreterInspection::Context(Box::new(preview)), emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Skills => {
                    let inspection = SkillInspection {
                        available: self.skills.clone(),
                        active: Vec::new(),
                        diagnostics: Vec::new(),
                    };
                    self.emit_inspection(
                        InterpreterInspection::Skills(Box::new(inspection)),
                        emit,
                    )?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Request(turn) => {
                    if let Some(request) = self.request(turn, emit)? {
                        self.emit_inspection(
                            InterpreterInspection::Request(Box::new(request)),
                            emit,
                        )?;
                    }
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::RequestDiff { before, after } => {
                    let earlier = self.request(Some(before), emit)?;
                    let later = self.request(Some(after), emit)?;
                    if let (Some(earlier), Some(later)) = (earlier, later) {
                        self.emit_inspection(
                            InterpreterInspection::RequestDiff {
                                before: Box::new(earlier),
                                after: Box::new(later),
                            },
                            emit,
                        )?;
                    }
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Diff => self.diff(emit),
            },
        }
    }

    fn cancel(&mut self) {
        self.cancellation.store(true, Ordering::SeqCst);
    }

    fn cancellation_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancellation)
    }

    fn skill_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for skill in &self.skills {
            names.push(skill.name.clone());
        }
        names
    }

    fn next_turn(&self) -> u64 {
        let turns = self
            .turns(&self.session)
            .map(|turns| turns.len())
            .unwrap_or(0);
        u64::try_from(turns).unwrap_or(u64::MAX).saturating_add(1)
    }

    fn session_name(&self) -> &str {
        &self.session
    }

    fn session_display_name(&self) -> &str {
        &self.session
    }
}

/// Builds the built-in interactive agent, with the workspace's skills named
/// in its instructions so the model can read the ones it needs.
fn built_in_agent(
    instructions: Option<&str>,
    skills: &[SkillSummary],
    step_budget: StepBudget,
) -> Result<AgentSpec, InterpreterError> {
    let mut body = instructions
        .unwrap_or(DEFAULT_INSTRUCTIONS)
        .trim()
        .to_owned();
    if !skills.is_empty() {
        body.push_str(
            "\n\nSkills available in this workspace; read a skill's file before using it:\n",
        );
        for skill in skills {
            body.push_str(&format!(
                "- {}: {} ({})\n",
                skill.name,
                skill.description,
                skill.path.display()
            ));
        }
    }
    let max_model_calls = match step_budget {
        StepBudget::Unlimited => usize::MAX,
        StepBudget::Limited(limit) => limit.get(),
    };
    let source = format!(
        "---\nname: Interactive\ndescription: Answers a person in an ansi session.\nsession: shared\nmax_model_calls: {max_model_calls}\nretry:\n  max_attempts: 1\n---\n{body}\n"
    );
    parse_agent(INTERACTIVE_AGENT, source.as_bytes())
        .map_err(|error| session_error(format!("cannot build the interactive agent: {error}")))
}

/// Discovers `skills/<name>/SKILL.md` in the workspace and under `~/.ansi`.
fn discover_skills(workspace: &Path) -> Vec<SkillSummary> {
    let mut roots = vec![(workspace.join("skills"), "project")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push((PathBuf::from(home).join(".ansi").join("skills"), "global"));
    }
    let mut skills = Vec::new();
    let mut seen = BTreeMap::new();
    for (root, scope) in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        for directory in paths {
            let path = directory.join("SKILL.md");
            let Ok(source) = fs::read(&path) else {
                continue;
            };
            let fallback = directory
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Ok(skill) = parse_skill(&fallback, &source) else {
                continue;
            };
            if seen.contains_key(&skill.name) {
                continue;
            }
            seen.insert(skill.name.clone(), ());
            skills.push(SkillSummary {
                name: skill.name,
                description: skill.description,
                path,
                scope: scope.to_owned(),
            });
        }
    }
    skills
}

/// Loads a prompt object and its component objects in link order.
fn load_prompt(
    dispatch: &Dispatch,
    prompt_object_id: &str,
) -> Result<
    Option<(ansi_substrate::Object, Vec<ansi_substrate::Object>)>,
    ansi_dispatch::DispatchError,
> {
    let Some(prompt) = dispatch.trace_object(prompt_object_id)? else {
        return Ok(None);
    };
    let mut components = Vec::new();
    for link in &prompt.links {
        if let Some(component) = dispatch.trace_object(link)? {
            components.push(component);
        }
    }
    Ok(Some((prompt, components)))
}

/// Turns a live observation into the events the REPL renders.
fn progress_events(observation: Observation) -> Vec<InterpreterEvent> {
    match observation {
        Observation::TextDelta { text } => vec![InterpreterEvent::AssistantDelta(text)],
        Observation::ReasoningDelta { text: _ } => Vec::new(),
        Observation::Status { status: _, text } => vec![InterpreterEvent::Status(text)],
        Observation::ToolCallStarted { name, input } => vec![tool_started(&name, &input)],
        Observation::ToolCallFinished {
            name,
            status: _,
            result,
        } => tool_finished(&name, &result),
    }
}

/// Projects one journal event into the durable output a turn replay shows.
fn recorded_output(event: &Event) -> Vec<RecordedOutput> {
    let payload = &event.payload;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    if event.event_type == MODEL_CALL_EVENT {
        let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
        if content.is_empty() {
            return Vec::new();
        }
        return vec![RecordedOutput::AssistantText(content.to_owned())];
    }
    if event.event_type == TOOL_STARTED_EVENT {
        let input = payload
            .get("input")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        return match tool_started(name, &input) {
            InterpreterEvent::ShellCommand(command) => vec![RecordedOutput::ShellCommand(command)],
            InterpreterEvent::ActionStarted(summary) => {
                vec![RecordedOutput::ActionStarted(summary)]
            }
            _other => Vec::new(),
        };
    }
    if event.event_type == TOOL_COMPLETED_EVENT || event.event_type == TOOL_FAILED_EVENT {
        let result = payload
            .get("result")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut output = Vec::new();
        for finished in tool_finished(name, &result) {
            match finished {
                InterpreterEvent::CommandResult(result) => {
                    output.push(RecordedOutput::CommandResult(result));
                }
                InterpreterEvent::FileEdited(path) => output.push(RecordedOutput::FileEdited(path)),
                InterpreterEvent::Error(error) => output.push(RecordedOutput::Error(error)),
                _other => {}
            }
        }
        return output;
    }
    if event.event_type == TURN_FAILED_EVENT {
        let reason = payload
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("aborted");
        return vec![RecordedOutput::Error(format!("turn aborted: {reason}"))];
    }
    Vec::new()
}

fn tool_started(name: &str, input: &Map<String, Value>) -> InterpreterEvent {
    let text = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match name {
        "bash" | "exec_command" => InterpreterEvent::ShellCommand(text("command")),
        "read" => InterpreterEvent::ActionStarted(ActionSummary::Read { path: text("path") }),
        "write" => InterpreterEvent::ActionStarted(ActionSummary::Write { path: text("path") }),
        "edit" | "patch" | "apply_patch" => {
            InterpreterEvent::ActionStarted(ActionSummary::Edit { path: text("path") })
        }
        "ls" => InterpreterEvent::ActionStarted(ActionSummary::Glob {
            pattern: text("path"),
        }),
        "grep" | "ast_grep" => InterpreterEvent::ActionStarted(ActionSummary::Search {
            pattern: text("pattern"),
        }),
        other => InterpreterEvent::ActionStarted(ActionSummary::Capability {
            tool: other.to_owned(),
        }),
    }
}

fn tool_finished(name: &str, result: &Map<String, Value>) -> Vec<InterpreterEvent> {
    let ok = result.get("ok") == Some(&Value::Bool(true));
    match name {
        "bash" | "exec_command" => {
            let Some(finished) = command_from_result(result) else {
                return Vec::new();
            };
            vec![InterpreterEvent::CommandResult(compact_command_result(
                &finished,
            ))]
        }
        "write" | "edit" | "patch" | "apply_patch" if ok => {
            let path = result
                .get("metadata")
                .and_then(|metadata| metadata.get("path"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if path.is_empty() {
                return Vec::new();
            }
            vec![InterpreterEvent::FileEdited(PathBuf::from(path))]
        }
        _other if ok => Vec::new(),
        other => {
            let message = result
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("failed");
            vec![InterpreterEvent::Error(format!("{other}: {message}"))]
        }
    }
}

fn command_finished(event: &Event) -> Option<CommandFinished> {
    if event.event_type != TOOL_COMPLETED_EVENT && event.event_type != TOOL_FAILED_EVENT {
        return None;
    }
    let name = event.payload.get("name").and_then(Value::as_str)?;
    if name != "bash" && name != "exec_command" {
        return None;
    }
    command_from_result(event.payload.get("result")?.as_object()?)
}

/// Rebuilds a finished command from the bash tool's result object.
fn command_from_result(result: &Map<String, Value>) -> Option<CommandFinished> {
    let metadata = result.get("metadata")?.as_object()?;
    let command = metadata.get("command")?.as_str()?.to_owned();
    let status = metadata.get("status").and_then(Value::as_i64).unwrap_or(-1);
    let timed_out = metadata.get("timed_out").and_then(Value::as_bool) == Some(true);
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
        .and_then(|first| first.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let termination = if timed_out {
        CommandTermination::TimedOut
    } else {
        CommandTermination::Exited {
            code: i32::try_from(status).unwrap_or(-1),
        }
    };
    Some(CommandFinished {
        command,
        termination,
        duration_millis: metadata
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        stdout: text,
        stdout_truncated: metadata
            .get("stdout_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        stderr: String::new(),
        stderr_truncated: metadata
            .get("stderr_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Runs a captured shell command for the person, not the model.
fn run_captured(command: &str, workspace: &Path) -> CommandFinished {
    let started = Instant::now();
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(workspace)
        .output();
    let duration_millis = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match output {
        Ok(output) => {
            let (stdout, stdout_truncated) = bounded(&String::from_utf8_lossy(&output.stdout));
            let (stderr, stderr_truncated) = bounded(&String::from_utf8_lossy(&output.stderr));
            let termination = match output.status.code() {
                Some(code) => CommandTermination::Exited { code },
                None => CommandTermination::Signaled {
                    signal: std::os::unix::process::ExitStatusExt::signal(&output.status),
                },
            };
            CommandFinished {
                command: command.to_owned(),
                termination,
                duration_millis,
                stdout,
                stdout_truncated,
                stderr,
                stderr_truncated,
            }
        }
        Err(error) => CommandFinished {
            command: command.to_owned(),
            termination: CommandTermination::Exited { code: -1 },
            duration_millis,
            stdout: String::new(),
            stdout_truncated: false,
            stderr: error.to_string(),
            stderr_truncated: false,
        },
    }
}

fn bounded(text: &str) -> (String, bool) {
    ansi_agent::bounded_output(text, CAPTURE_LIMIT)
}

/// Renders a captured shell run as a user message for the model's timeline.
fn shell_payload(finished: &CommandFinished) -> Map<String, Value> {
    let status = match finished.termination {
        CommandTermination::Exited { code } => format!("exit status {code}"),
        CommandTermination::Signaled { signal: _ } => "terminated by signal".to_owned(),
        CommandTermination::TimedOut => "timed out".to_owned(),
    };
    let mut content = format!("I ran `{}` in the workspace ({status}).", finished.command);
    if !finished.stdout.is_empty() {
        content.push_str(&format!("\n\nstdout:\n{}", finished.stdout));
    }
    if !finished.stderr.is_empty() {
        content.push_str(&format!("\n\nstderr:\n{}", finished.stderr));
    }
    json!({
        "command": finished.command,
        "status": status,
        "content": content,
        "_timeline_type": "user_message",
    })
    .as_object()
    .cloned()
    .unwrap_or_default()
}

fn fresh_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let nonce = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let identity = format!("{nanos}:{}:{nonce}", std::process::id());
    let address = derive(Domain::SessionName, identity.as_bytes()).to_hex();
    format!("session-{}", &address[..16])
}

fn now_ms() -> Result<i64, InterpreterError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| session_error(error.to_string()))?;
    i64::try_from(duration.as_millis()).map_err(|error| session_error(error.to_string()))
}

fn runtime_identity(now: i64) -> Result<RuntimeEventIdentity, InterpreterError> {
    RuntimeEventIdentity::new(format!("runtime_{}", Uuid::new_v4()), now)
        .map_err(|error| session_error(error.to_string()))
}

fn parse_id<T: FromStr>(text: &str) -> Result<T, InterpreterError>
where
    T::Err: std::fmt::Display,
{
    T::from_str(text).map_err(|error| session_error(error.to_string()))
}

fn session_error(message: impl Into<String>) -> InterpreterError {
    SessionError::io(message).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_agent_lists_workspace_skills_in_its_instructions() {
        let skills = vec![SkillSummary {
            name: "release".to_owned(),
            description: "Cuts a release.".to_owned(),
            path: PathBuf::from("/w/skills/release/SKILL.md"),
            scope: "project".to_owned(),
        }];

        let agent = built_in_agent(Some("Be brief."), &skills, StepBudget::Unlimited)
            .expect("agent parses");

        assert_eq!(agent.slug, INTERACTIVE_AGENT);
        assert!(agent.instructions.starts_with("Be brief."));
        assert!(agent.instructions.contains("release: Cuts a release."));
        assert!(agent.tools_inherit);
    }

    #[test]
    fn bash_results_become_command_results_and_edits_become_file_notices() {
        let bash = json!({
            "ok": false,
            "content": [{"type": "text", "text": "boom"}],
            "metadata": {"command": "false", "status": 1, "duration_ms": 3, "timed_out": false,
                         "stdout_truncated": false, "stderr_truncated": false},
        });
        let events = tool_finished("bash", bash.as_object().unwrap());
        let [InterpreterEvent::CommandResult(result)] = events.as_slice() else {
            panic!("bash results must render as command results");
        };
        assert_eq!(result.exit_code, Some(1));

        let edit = json!({"ok": true, "metadata": {"path": "src/lib.rs"}});
        assert_eq!(
            tool_finished("edit", edit.as_object().unwrap()),
            vec![InterpreterEvent::FileEdited(PathBuf::from("src/lib.rs"))]
        );
        let failed = json!({"ok": false, "error": {"code": "missing", "message": "no file"}});
        assert_eq!(
            tool_finished("read", failed.as_object().unwrap()),
            vec![InterpreterEvent::Error("read: no file".to_owned())]
        );
    }

    #[test]
    fn started_tools_render_as_shell_commands_or_actions() {
        let input = json!({"command": "ls -la"}).as_object().cloned().unwrap();
        assert_eq!(
            tool_started("bash", &input),
            InterpreterEvent::ShellCommand("ls -la".to_owned())
        );
        let input = json!({"path": "README.md"}).as_object().cloned().unwrap();
        assert_eq!(
            tool_started("read", &input),
            InterpreterEvent::ActionStarted(ActionSummary::Read {
                path: "README.md".to_owned()
            })
        );
    }
}
