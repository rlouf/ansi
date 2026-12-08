//! Bridges a running agent worker back to the runtime actor: event sink,
//! draft recorder, transient observer, and context state provider.

use super::*;

/// How often a command that waits for its turn's locks checks whether the
/// turn was aborted.
const LOCK_WAIT_POLL: Duration = Duration::from_millis(50);

/// Sends one agent worker's facts and observations to the runtime actor.
#[derive(Clone, Debug)]
pub(crate) struct AgentEventSink {
    pub(in crate::runtime) sender: mpsc::Sender<RuntimeCommand>,
}

impl AgentEventSink {
    pub(crate) fn record(
        &self,
        event_id: &str,
        draft: &DraftEvent,
    ) -> Result<String, ansi_agent::AgentError> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::RecordAgentDraft {
                event_id: event_id.to_owned(),
                draft: draft.clone(),
                reply,
            })
            .map_err(|_error| {
                ansi_agent::AgentError::durability("the runtime actor is not running")
            })?;
        receiver
            .recv()
            .map_err(|_error| {
                ansi_agent::AgentError::durability(
                    "the runtime actor stopped before it stored an agent draft",
                )
            })?
            .map_err(ansi_agent::AgentError::durability)
    }

    pub(in crate::runtime) fn observe(&self, progress: AgentProgress) {
        let _sent = self.sender.send(RuntimeCommand::AgentProgress { progress });
    }

    pub(crate) fn record_trace(
        &self,
        trace: &ansi_agent::TraceBatch,
    ) -> Result<(), ansi_agent::AgentError> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::RecordAgentTrace {
                trace: trace.clone(),
                reply,
            })
            .map_err(|_error| {
                ansi_agent::AgentError::durability("the runtime actor is not running")
            })?;
        receiver
            .recv()
            .map_err(|_error| {
                ansi_agent::AgentError::durability(
                    "the runtime actor stopped before it stored an agent trace",
                )
            })?
            .map_err(ansi_agent::AgentError::durability)
    }

    /// Waits until the turn of `session_id` holds its locks.
    ///
    /// A turn gives its locks up while it waits for work it delegated, and
    /// has them back before the read it waits in returns. A read left in
    /// the background, or one a timeout ended, does not hold the turn, so
    /// every command asks here first: a turn that has its locks is answered
    /// at once, and one that does not waits until whoever took them is done.
    ///
    /// # Errors
    ///
    /// Returns an error when the turn is aborted while it waits, or the
    /// runtime stops.
    pub(in crate::runtime) fn hold_locks(
        &self,
        session_id: &str,
        abort: &dyn ansi_agent::AbortSignal,
    ) -> Result<(), ansi_agent::AgentError> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::HoldLocks {
                session_id: session_id.to_owned(),
                reply,
            })
            .map_err(|_error| {
                ansi_agent::AgentError::durability("the runtime actor is not running")
            })?;
        loop {
            match receiver.recv_timeout(LOCK_WAIT_POLL) {
                Ok(()) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(reason) = abort.reason() {
                        return Err(ansi_agent::AgentError::tool(format!(
                            "tool execution aborted: {reason}"
                        )));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ansi_agent::AgentError::durability(
                        "the runtime actor stopped before the turn had its locks back",
                    ));
                }
            }
        }
    }

    pub(in crate::runtime) fn drain_steer(
        &self,
        session_id: &str,
    ) -> Result<Vec<ansi_agent::SteerMessage>, ansi_agent::AgentError> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::DrainSteer {
                session_id: session_id.to_owned(),
                reply,
            })
            .map_err(|_error| {
                ansi_agent::AgentError::durability("the runtime actor is not running")
            })?;
        receiver.recv().map_err(|_error| {
            ansi_agent::AgentError::durability(
                "the runtime actor stopped before draining steering messages",
            )
        })
    }
}

pub(in crate::runtime) struct RuntimeSteerInbox {
    session_id: String,
    sink: Option<AgentEventSink>,
}

impl RuntimeSteerInbox {
    pub(in crate::runtime) fn new(session_id: String, sink: Option<AgentEventSink>) -> Self {
        Self { session_id, sink }
    }
}

impl ansi_agent::SteerInbox for RuntimeSteerInbox {
    fn drain(&mut self) -> Result<Vec<ansi_agent::SteerMessage>, ansi_agent::AgentError> {
        match &self.sink {
            Some(sink) => sink.drain_steer(&self.session_id),
            None => Ok(Vec::new()),
        }
    }
}

pub(in crate::runtime) struct RuntimeDraftRecorder {
    pub(super) sink: Option<AgentEventSink>,
}

impl RuntimeDraftRecorder {
    pub(in crate::runtime) fn new(sink: Option<AgentEventSink>) -> Self {
        Self { sink }
    }
}

impl ansi_agent::DraftRecorder for RuntimeDraftRecorder {
    fn record(
        &mut self,
        event_id: &str,
        draft: &DraftEvent,
    ) -> Result<String, ansi_agent::AgentError> {
        match &self.sink {
            Some(sink) => sink.record(event_id, draft),
            None => Ok(event_id.to_owned()),
        }
    }

    fn record_trace(
        &mut self,
        trace: &ansi_agent::TraceBatch,
    ) -> Result<(), ansi_agent::AgentError> {
        match &self.sink {
            Some(sink) => sink.record_trace(trace),
            None => Ok(()),
        }
    }
}

pub(in crate::runtime) struct RuntimeAgentObserver {
    environment: Arc<crate::environment::Environment>,
    pub(super) sink: Option<AgentEventSink>,
    pub(super) queue_item_id: String,
    pub(super) agent_slug: String,
    pub(super) session_id: String,
    pub(super) run_id: String,
}

impl RuntimeAgentObserver {
    pub(in crate::runtime) fn new(
        task: &AgentTask,
        environment: Arc<crate::environment::Environment>,
    ) -> Self {
        Self {
            environment,
            sink: task.event_sink.clone(),
            queue_item_id: task.queue_item_id.clone(),
            agent_slug: task.agent.slug.clone(),
            session_id: task.session_id.clone(),
            run_id: task.run_id.clone(),
        }
    }
}

impl ansi_agent::AgentObserver for RuntimeAgentObserver {
    fn context_prepared(
        &mut self,
        prompt: &ansi_agent::PromptBuild,
        invocation: &ansi_agent::AgentInvocation,
    ) -> Result<(), ansi_agent::AgentError> {
        self.environment
            .publish_context(&self.session_id, prompt, invocation)
            .map_err(|error| ansi_agent::AgentError::model(error.to_string()))
    }

    fn observe(&mut self, observation: ansi_agent::Observation) {
        let Some(sink) = &self.sink else {
            return;
        };
        sink.observe(AgentProgress {
            queue_item_id: self.queue_item_id.clone(),
            agent_slug: self.agent_slug.clone(),
            session_id: self.session_id.clone(),
            run_id: self.run_id.clone(),
            observation,
        });
    }
}

pub(in crate::runtime) struct RuntimeContextStateProvider {
    session_id: String,
    environment: Arc<crate::environment::Environment>,
}

impl RuntimeContextStateProvider {
    pub(in crate::runtime) fn new(
        session_id: &str,
        environment: Arc<crate::environment::Environment>,
    ) -> Self {
        Self {
            session_id: session_id.to_owned(),
            environment,
        }
    }
}

impl ansi_agent::ContextStateProvider for RuntimeContextStateProvider {
    fn context_state(&mut self) -> Result<ansi_agent::ContextState, ansi_agent::AgentError> {
        self.environment
            .context_state(&self.session_id)
            .map_err(|error| ansi_agent::AgentError::prompt(error.to_string()))
    }
}
