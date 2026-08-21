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
use crate::semantic::observation::Observation;

use super::backend::{ReplBackendError, emit_recorded};
use super::render::{FilePaths, render_action, render_observation};
use super::{ActivityKind, ReplActivity, ReplOutput};

struct BackendAgentEvents<'a> {
    emit: &'a mut dyn FnMut(ReplOutput),
    output: &'a mut Vec<ReplOutput>,
    paths: FilePaths,
    deferred: Vec<Observation>,
    streamed_text: String,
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
            streamed_text: String::new(),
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

    fn finish_failed_activity(&mut self, error: String) {
        let activity = self.activity.take();
        self.emit_output(ReplOutput::Error(error));
        let Some(activity) = activity else {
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

    fn discard_activity(&mut self) {
        self.activity = None;
    }

    fn finish_remaining_activity(&mut self) {
        let Some(activity) = &self.activity else {
            return;
        };
        match activity.kind {
            ActivityKind::Thinking { attempt: _attempt } => self.finish_activity(),
            ActivityKind::Running => self.discard_activity(),
        }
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
                self.streamed_text.push_str(&text);
                self.emit_output(ReplOutput::AssistantDelta(text));
            }
            CodingAgentEvent::ActionStarted(action) => {
                self.finish_activity();
                if let Some(output) = render_action(&action, &self.paths) {
                    self.emit_output(output);
                }
                self.start_activity(ActivityKind::Running);
            }
            CodingAgentEvent::Observation(observation) => match observation {
                Observation::StaleAction(_) | Observation::ActionRejected(_) => {
                    let Some(ReplOutput::Error(error)) =
                        render_observation(&observation, &self.paths)
                    else {
                        unreachable!("failed observations render as errors")
                    };
                    self.finish_failed_activity(error);
                }
                Observation::FileWritten(_) | Observation::EditApplied(_) => {
                    self.finish_activity();
                    self.deferred.push(observation);
                }
                Observation::WorkspaceObserved(_)
                | Observation::FileRead(_)
                | Observation::FilesFound(_)
                | Observation::SearchCompleted(_)
                | Observation::CommandFinished(_) => {
                    self.finish_activity();
                    if let Some(output) = render_observation(&observation, &self.paths) {
                        self.emit_output(output);
                    }
                }
            },
            CodingAgentEvent::CapabilityStarted(invocation) => {
                self.finish_activity();
                self.emit_output(ReplOutput::Status(format!(
                    "using capability {}",
                    invocation.capability_id().as_str()
                )));
                self.start_activity(ActivityKind::Running);
            }
            CodingAgentEvent::CapabilityFinished { error } => match error {
                Some(error) => {
                    self.finish_failed_activity(format!("capability failed ({error:?})"));
                }
                None => self.finish_activity(),
            },
            CodingAgentEvent::ExecutionFailed { error } => {
                self.finish_failed_activity(error);
            }
            CodingAgentEvent::ModelRetry { attempt, error } => {
                self.finish_activity();
                self.streamed_text.clear();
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
    pub(super) streamed_text: String,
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
    events.finish_remaining_activity();
    AgentRun {
        result,
        streamed_text: events.streamed_text,
        deferred: events.deferred,
    }
}

#[cfg(test)]
mod tests {
    use crate::capability::{CapabilityErrorCode, CapabilityId, CapabilityInvocation};

    use super::*;

    #[test]
    fn successful_capability_completion_finishes_its_running_activity() {
        let mut emitted = Vec::new();
        let mut output = Vec::new();
        {
            let mut emit = |event| emitted.push(event);
            let mut events = BackendAgentEvents::new(&mut emit, &mut output, FilePaths::new());
            events.handle(CodingAgentEvent::CapabilityStarted(
                CapabilityInvocation::new(
                    CapabilityId::new("project.lookup_ticket"),
                    serde_json::json!({}),
                ),
            ));
            events.handle(CodingAgentEvent::CapabilityFinished { error: None });
        }

        let finished = emitted.iter().any(|event| {
            matches!(
                event,
                ReplOutput::ActivityFinished(ReplActivity {
                    kind: ActivityKind::Running,
                    elapsed_millis: _elapsed_millis,
                })
            )
        });
        assert!(finished);
        assert_eq!(
            output,
            vec![ReplOutput::Status(String::from(
                "using capability project.lookup_ticket"
            ))]
        );
    }

    #[test]
    fn failed_capability_completion_keeps_durable_evidence() {
        let mut emitted = Vec::new();
        let mut output = Vec::new();
        {
            let mut emit = |event| emitted.push(event);
            let mut events = BackendAgentEvents::new(&mut emit, &mut output, FilePaths::new());
            events.handle(CodingAgentEvent::CapabilityStarted(
                CapabilityInvocation::new(
                    CapabilityId::new("project.lookup_ticket"),
                    serde_json::json!({}),
                ),
            ));
            events.handle(CodingAgentEvent::CapabilityFinished {
                error: Some(CapabilityErrorCode::Io),
            });
        }

        assert_eq!(
            output,
            vec![
                ReplOutput::Status(String::from("using capability project.lookup_ticket")),
                ReplOutput::Error(String::from("capability failed (Io)")),
            ]
        );
        let error = emitted
            .iter()
            .position(|event| {
                matches!(
                    event,
                    ReplOutput::Error(message) if message == "capability failed (Io)"
                )
            })
            .unwrap();
        let finished = emitted
            .iter()
            .position(|event| {
                matches!(
                    event,
                    ReplOutput::ActivityFinished(ReplActivity {
                        kind: ActivityKind::Running,
                        elapsed_millis: _elapsed_millis,
                    })
                )
            })
            .unwrap();
        assert!(error < finished);
    }
}
