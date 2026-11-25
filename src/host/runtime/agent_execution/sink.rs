//! Bridges a running agent worker back to the runtime actor: event sink,
//! draft recorder, transient observer, and pause-aware model gateway.

use super::*;

/// Sends one agent worker's facts and observations to the runtime actor.
#[derive(Clone, Debug)]
pub(in crate::host) struct AgentEventSink {
    pub(in crate::host::runtime) sender: mpsc::Sender<RuntimeCommand>,
}

impl AgentEventSink {
    #[cfg(test)]
    pub(in crate::host::runtime) fn executor_open(
        &self,
        session: &str,
        run: &str,
        cwd: &Path,
    ) -> Result<ExecutorLease, RuntimeError> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::ExecutorOpen {
                session: session.to_owned(),
                run: run.to_owned(),
                cwd: cwd.to_path_buf(),
                reply,
            })
            .map_err(|_error| RuntimeError::new("the runtime actor stopped"))?;
        receiver
            .recv()
            .map_err(|_error| RuntimeError::new("the runtime actor stopped"))?
    }

    pub(in crate::host::runtime) fn session_control(
        &self,
        params: Value,
    ) -> Result<Value, RuntimeError> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::SessionControl {
                params: params.as_object().cloned().unwrap_or_default(),
                reply,
            })
            .map_err(|_error| RuntimeError::new("the runtime actor stopped"))?;
        receiver
            .recv()
            .map_err(|_error| RuntimeError::new("the runtime actor stopped"))?
    }

    pub(in crate::host) fn record(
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

    pub(in crate::host::runtime) fn observe(&self, progress: AgentProgress) {
        let _sent = self.sender.send(RuntimeCommand::AgentProgress { progress });
    }

    pub(in crate::host) fn record_trace(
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

    pub(in crate::host::runtime) fn record_delivery(
        &self,
        transition: DeliveryTransition,
    ) -> Result<(), RuntimeError> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::RecordDelivery { transition, reply })
            .map_err(|_error| RuntimeError::new("the runtime actor stopped"))?;
        receiver
            .recv()
            .map_err(|_error| RuntimeError::new("the runtime actor stopped"))?
    }
}

pub(in crate::host::runtime) struct RuntimeDraftRecorder {
    pub(super) sink: Option<AgentEventSink>,
}

impl RuntimeDraftRecorder {
    pub(in crate::host::runtime) fn new(sink: Option<AgentEventSink>) -> Self {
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

pub(in crate::host::runtime) struct RuntimeAgentObserver {
    environment: Arc<crate::host::environment::Environment>,
    pub(super) sink: Option<AgentEventSink>,
    pub(super) queue_item_id: String,
    pub(super) agent_slug: String,
    pub(super) session_id: String,
    pub(super) run_id: String,
}

impl RuntimeAgentObserver {
    pub(in crate::host::runtime) fn new(
        task: &AgentTask,
        environment: Arc<crate::host::environment::Environment>,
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

pub(in crate::host::runtime) struct RuntimeContextStateProvider {
    session_id: String,
    environment: Arc<crate::host::environment::Environment>,
}

impl RuntimeContextStateProvider {
    pub(in crate::host::runtime) fn new(
        session_id: &str,
        environment: Arc<crate::host::environment::Environment>,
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

pub(in crate::host::runtime) struct RuntimeModelGateway {
    pub(super) gateway: ansi_agent::HttpModelGateway,
    pub(super) sink: Option<AgentEventSink>,
    pub(super) run: String,
}

impl ansi_agent::ModelGateway for RuntimeModelGateway {
    fn generate<'a>(
        &'a mut self,
        input: &'a ansi_agent::ModelInput,
        request: &'a ansi_agent::ModelRequest,
        observer: &'a mut dyn ansi_agent::AgentObserver,
        abort: &'a dyn ansi_agent::AbortSignal,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<ansi_agent::ModelOutput, ansi_agent::AgentError>,
                > + 'a,
        >,
    > {
        Box::pin(async move {
            if let Some(sink) = &self.sink {
                loop {
                    if abort.reason().is_some() {
                        return Err(ansi_agent::AgentError::model("the turn was cancelled"));
                    }
                    let ready = sink
                        .session_control(Value::Object(
                            crate::host::SessionRequest::Resume {
                                run: self.run.clone(),
                            }
                            .to_params(),
                        ))
                        .map_err(|error| ansi_agent::AgentError::model(error.to_string()))?;
                    if ready == Value::Bool(true) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
            self.gateway.generate(input, request, observer, abort).await
        })
    }
}
