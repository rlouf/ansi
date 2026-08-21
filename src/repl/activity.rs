//! Bridges concurrent agent activity into ordered interactive output.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::provider::model::{CancellationToken, ConversationModel};
use crate::runtime::agent::{
    AgentEnvironment, CodingAgent, CodingAgentError, CodingAgentEvent, CodingAgentEventSink,
};
use crate::runtime::session::SessionEvent;
use crate::semantic::action::Action;
use crate::semantic::observation::Observation;

use super::backend::{ReplBackendError, emit_recorded};
use super::render::{FilePaths, render_action, render_observation};
use super::{ActivityKind, ReplActivity, ReplOutput};

struct BackendAgentEvents<'a> {
    emit: &'a mut dyn FnMut(ReplOutput),
    output: &'a mut Vec<ReplOutput>,
    paths: FilePaths,
    deferred: Vec<Observation>,
    streamed: bool,
    activity: Option<ActiveActivity>,
}

struct ActiveActivity {
    kind: ActivityKind,
    started: Instant,
    reported_second: u64,
}

impl<'a> BackendAgentEvents<'a> {
    fn new(
        emit: &'a mut dyn FnMut(ReplOutput),
        output: &'a mut Vec<ReplOutput>,
        paths: FilePaths,
    ) -> Self {
        Self {
            emit,
            output,
            paths,
            deferred: Vec::new(),
            streamed: false,
            activity: None,
        }
    }

    fn emit_output(&mut self, output: ReplOutput) {
        emit_recorded(output, self.emit, self.output);
    }

    fn emit_transient(&mut self, output: ReplOutput) {
        (self.emit)(output);
    }

    fn start_activity(&mut self, kind: ActivityKind) {
        self.finish_activity();
        self.activity = Some(ActiveActivity {
            kind,
            started: Instant::now(),
            reported_second: 0,
        });
        self.emit_transient(ReplOutput::Activity(ReplActivity {
            kind,
            elapsed_millis: 0,
        }));
    }

    fn finish_activity(&mut self) {
        let Some(activity) = self.activity.take() else {
            return;
        };
        let elapsed_millis = activity
            .started
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        self.emit_transient(ReplOutput::ActivityFinished(ReplActivity {
            kind: activity.kind,
            elapsed_millis,
        }));
    }

    fn finish_model_activity(&mut self, attempt: usize, elapsed_millis: u64) {
        let Some(activity) = self.activity.take() else {
            return;
        };
        let expected = ActivityKind::Thinking { attempt };
        let elapsed_millis = if activity.kind == expected {
            elapsed_millis
        } else {
            activity
                .started
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64
        };
        self.emit_transient(ReplOutput::ActivityFinished(ReplActivity {
            kind: activity.kind,
            elapsed_millis,
        }));
    }

    fn tick(&mut self) {
        let Some(activity) = &mut self.activity else {
            return;
        };
        let elapsed = activity.started.elapsed();
        let second = elapsed.as_secs();
        if second == 0 || second == activity.reported_second {
            return;
        }
        activity.reported_second = second;
        let status = ReplActivity {
            kind: activity.kind,
            elapsed_millis: elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
        };
        self.emit_transient(ReplOutput::Activity(status));
    }

    fn handle(&mut self, event: CodingAgentEvent) {
        match event {
            CodingAgentEvent::ModelStarted { attempt } => {
                self.start_activity(ActivityKind::Thinking { attempt });
            }
            CodingAgentEvent::ModelFinished {
                attempt,
                elapsed_millis,
            } => self.finish_model_activity(attempt, elapsed_millis),
            CodingAgentEvent::AssistantDelta(text) => {
                self.finish_activity();
                self.streamed = true;
                self.emit_output(ReplOutput::AssistantDelta(text));
            }
            CodingAgentEvent::ActionStarted(action) => {
                self.finish_activity();
                let running = match &action {
                    Action::Bash(_bash) => true,
                    Action::Read(_read) => false,
                    Action::Write(_write) => false,
                    Action::Edit(_edit) => false,
                    Action::Glob(_glob) => false,
                    Action::Search(_search) => false,
                };
                if let Some(output) = render_action(&action, &self.paths) {
                    self.emit_output(output);
                }
                if running {
                    self.start_activity(ActivityKind::Running);
                }
            }
            CodingAgentEvent::Observation(observation) => {
                self.finish_activity();
                match observation {
                    Observation::FileWritten(_) | Observation::EditApplied(_) => {
                        self.deferred.push(observation);
                    }
                    Observation::WorkspaceObserved(_)
                    | Observation::FileRead(_)
                    | Observation::FilesFound(_)
                    | Observation::SearchCompleted(_)
                    | Observation::CommandFinished(_)
                    | Observation::StaleAction(_)
                    | Observation::ActionRejected(_) => {
                        if let Some(output) = render_observation(&observation, &self.paths) {
                            self.emit_output(output);
                        }
                    }
                }
            }
            CodingAgentEvent::CapabilityStarted(invocation) => {
                self.finish_activity();
                self.emit_output(ReplOutput::Status(format!(
                    "using capability {}",
                    invocation.capability_id().as_str()
                )));
                self.start_activity(ActivityKind::Running);
            }
            CodingAgentEvent::ModelRetry { attempt, error } => {
                self.finish_activity();
                self.emit_output(ReplOutput::Status(format!(
                    "model attempt {attempt} failed; retrying: {error}"
                )));
            }
        }
    }
}

struct ChannelAgentEvents {
    sender: mpsc::Sender<AgentMessage>,
    cancellation: Arc<AtomicBool>,
}

enum AgentMessage {
    Event(CodingAgentEvent),
    Checkpoint {
        event: Box<SessionEvent>,
        acknowledgement: mpsc::SyncSender<Result<(), String>>,
    },
}

impl CodingAgentEventSink for ChannelAgentEvents {
    fn emit(&mut self, event: CodingAgentEvent) {
        let _result = self.sender.send(AgentMessage::Event(event));
    }

    fn cancellation_token(&self) -> CancellationToken {
        CancellationToken::from_flag(Arc::clone(&self.cancellation))
    }

    fn wants_model_streaming(&self) -> bool {
        true
    }

    fn checkpoint(&mut self, event: &SessionEvent) -> Result<(), String> {
        let (sender, receiver) = mpsc::sync_channel(0);
        self.sender
            .send(AgentMessage::Checkpoint {
                event: Box::new(event.clone()),
                acknowledgement: sender,
            })
            .map_err(|error| error.to_string())?;
        receiver.recv().map_err(|error| error.to_string())?
    }
}

pub(super) struct AgentRun<R> {
    pub(super) result: Result<R, ReplBackendError>,
    pub(super) streamed: bool,
    pub(super) deferred: Vec<Observation>,
}

pub(super) fn run_with_agent_events<M, T, R>(
    agent: &mut CodingAgent<M, T>,
    cancellation: Arc<AtomicBool>,
    paths: FilePaths,
    emit: &mut dyn FnMut(ReplOutput),
    output: &mut Vec<ReplOutput>,
    mut checkpoint: impl FnMut(&SessionEvent) -> Result<(), ReplBackendError>,
    operation: impl FnOnce(
        &mut CodingAgent<M, T>,
        &mut dyn CodingAgentEventSink,
    ) -> Result<R, CodingAgentError>
    + Send,
) -> AgentRun<R>
where
    M: ConversationModel,
    T: AgentEnvironment,
    R: Send,
{
    let mut events = BackendAgentEvents::new(emit, output, paths);
    let result = thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        let worker = scope.spawn(move || {
            let mut sink = ChannelAgentEvents {
                sender,
                cancellation,
            };
            operation(agent, &mut sink)
        });
        loop {
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(AgentMessage::Event(event)) => events.handle(event),
                Ok(AgentMessage::Checkpoint {
                    event,
                    acknowledgement,
                }) => {
                    let result = checkpoint(&event).map_err(|error| error.to_string());
                    let _result = acknowledgement.send(result);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => events.tick(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        worker
            .join()
            .map_err(|_panic| ReplBackendError::Session {
                message: String::from("agent execution worker panicked"),
            })?
            .map_err(ReplBackendError::Agent)
    });
    events.finish_activity();
    AgentRun {
        result,
        streamed: events.streamed,
        deferred: events.deferred,
    }
}
