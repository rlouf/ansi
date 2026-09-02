//! Bridges concurrent agent activity into ordered interactive output.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::capability::CancellationToken;
use crate::provider::model::ConversationModel;
use crate::runtime::agent::CheckpointError;
use crate::runtime::agent::{
    CodingAgent, CodingAgentError, CodingAgentEvent, CodingAgentEventSink,
};
use crate::runtime::journal::RuntimeCheckpoint;
use crate::semantic::observation::Observation;
use crate::transcript::SessionErrorKind;

use super::driver::{InterpreterError, emit_recorded};
use super::record::{FilePaths, ObservationOutput, observe, render_action};
use super::{ActivityKind, InterpreterActivity, InterpreterEvent};
use crate::transcript::output::{ActionSummary, RecordedOutput};

struct BackendAgentEvents<'a> {
    emit: &'a mut dyn FnMut(InterpreterEvent),
    output: &'a mut Vec<RecordedOutput>,
    paths: FilePaths,
    deferred: Vec<Observation>,
    streamed_text: String,
    activity: Option<ActiveActivity>,
    action: Option<ActionSummary>,
}

struct ActiveActivity {
    kind: ActivityKind,
    started: Instant,
    reported_second: u64,
}

impl<'a> BackendAgentEvents<'a> {
    fn new(
        emit: &'a mut dyn FnMut(InterpreterEvent),
        output: &'a mut Vec<RecordedOutput>,
        paths: FilePaths,
    ) -> Self {
        Self {
            emit,
            output,
            paths,
            deferred: Vec::new(),
            streamed_text: String::new(),
            activity: None,
            action: None,
        }
    }

    fn emit_output(&mut self, output: RecordedOutput) {
        emit_recorded(output, self.emit, self.output);
    }

    fn start_action(&mut self, output: RecordedOutput) {
        self.finish_activity();
        self.action = match &output {
            RecordedOutput::ActionStarted(summary) => Some(summary.clone()),
            RecordedOutput::ShellCommand(_command) => None,
            RecordedOutput::AssistantText(_)
            | RecordedOutput::AssistantDelta(_)
            | RecordedOutput::CommandResult(_)
            | RecordedOutput::FileEdited(_)
            | RecordedOutput::Status(_)
            | RecordedOutput::Notice(_)
            | RecordedOutput::Error(_) => None,
        };
        self.emit_output(output);
        self.start_activity(ActivityKind::Running);
    }

    /// Reports the started action as finished once its observation arrived.
    fn finish_action(&mut self) {
        self.finish_activity();
        let Some(summary) = self.action.take() else {
            return;
        };
        self.emit_transient(InterpreterEvent::ActionFinished(summary));
    }

    fn fail_action(&mut self, error: String) {
        self.action = None;
        self.finish_failed_activity(error);
    }

    fn emit_transient(&mut self, output: InterpreterEvent) {
        (self.emit)(output);
    }

    fn start_activity(&mut self, kind: ActivityKind) {
        self.finish_activity();
        self.activity = Some(ActiveActivity {
            kind,
            started: Instant::now(),
            reported_second: 0,
        });
        self.emit_transient(InterpreterEvent::Activity(InterpreterActivity {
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
        self.emit_transient(InterpreterEvent::ActivityFinished(InterpreterActivity {
            kind: activity.kind,
            elapsed_millis,
        }));
    }

    fn finish_failed_activity(&mut self, error: String) {
        let activity = self.activity.take();
        self.emit_output(RecordedOutput::Error(error));
        let Some(activity) = activity else {
            return;
        };
        let elapsed_millis = activity
            .started
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        self.emit_transient(InterpreterEvent::ActivityFinished(InterpreterActivity {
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
        self.emit_transient(InterpreterEvent::ActivityFinished(InterpreterActivity {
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
        let status = InterpreterActivity {
            kind: activity.kind,
            elapsed_millis: elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
        };
        self.emit_transient(InterpreterEvent::Activity(status));
    }

    /// Learns file labels from every observation so the first read of a file
    /// is rendered by path rather than by opaque reference.
    fn learn_paths(&mut self, observation: &Observation) -> ObservationOutput {
        match observation {
            Observation::WorkspaceObserved(workspace) => {
                for file in &workspace.files {
                    self.paths.insert(file.file, file.path.clone());
                }
            }
            Observation::FilesFound(found) => {
                for file in &found.files {
                    self.paths.insert(file.file, file.path.clone());
                }
            }
            Observation::SearchCompleted(search) => {
                for file in &search.files {
                    self.paths.insert(file.file, file.path.clone());
                }
            }
            Observation::FileWritten(written) => {
                self.paths.insert(written.file, written.path.clone());
            }
            Observation::FileRead(_)
            | Observation::EditApplied(_)
            | Observation::CommandFinished(_)
            | Observation::ActionRejected(_) => {}
        }
        observe(observation)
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
                self.emit_output(RecordedOutput::AssistantDelta(text));
            }
            CodingAgentEvent::ActionStarted(action) => {
                let output = render_action(&action, &self.paths);
                self.start_action(output);
            }
            CodingAgentEvent::Observation(observation) => match self.learn_paths(&observation) {
                ObservationOutput::Rejected(error) => self.fail_action(error),
                ObservationOutput::Deferred => {
                    self.finish_action();
                    self.deferred.push(observation);
                }
                ObservationOutput::Recorded(output) => {
                    self.finish_action();
                    self.emit_output(output);
                }
                ObservationOutput::Silent => self.finish_action(),
            },
            CodingAgentEvent::CapabilityStarted(invocation) => {
                self.start_action(RecordedOutput::ActionStarted(ActionSummary::Capability {
                    tool: invocation.tool_id().as_str().to_owned(),
                }));
            }
            CodingAgentEvent::CapabilityFinished { error } => match error {
                Some(error) => self.fail_action(format!("capability failed ({error:?})")),
                None => self.finish_action(),
            },
            CodingAgentEvent::ExecutionFailed { error } => self.fail_action(error),
            CodingAgentEvent::ModelRetry { attempt, error } => {
                self.finish_activity();
                self.streamed_text.clear();
                self.emit_output(RecordedOutput::Status(format!(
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
        checkpoint: Box<RuntimeCheckpoint>,
        acknowledgement: mpsc::SyncSender<Result<(), CheckpointError>>,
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

    fn checkpoint(&mut self, checkpoint: &RuntimeCheckpoint) -> Result<(), CheckpointError> {
        let (sender, receiver) = mpsc::sync_channel(0);
        self.sender
            .send(AgentMessage::Checkpoint {
                checkpoint: Box::new(checkpoint.clone()),
                acknowledgement: sender,
            })
            .map_err(|error| CheckpointError::Io(error.to_string()))?;
        receiver
            .recv()
            .map_err(|error| CheckpointError::Io(error.to_string()))?
    }
}

fn checkpoint_error(error: InterpreterError) -> CheckpointError {
    let message = error.to_string();
    match error {
        InterpreterError::Session(session) => match session.kind() {
            SessionErrorKind::LeaseHeld => CheckpointError::LeaseLost(message),
            SessionErrorKind::Conflict => CheckpointError::Conflict(message),
            SessionErrorKind::Corrupt
            | SessionErrorKind::NotFound
            | SessionErrorKind::Version
            | SessionErrorKind::Io
            | SessionErrorKind::Invalid => CheckpointError::Io(message),
        },
        InterpreterError::Agent(_)
        | InterpreterError::StepLimit { limit: _ }
        | InterpreterError::UserShell { message: _ } => CheckpointError::Io(message),
    }
}

pub(super) struct AgentRun<R> {
    pub(super) result: Result<R, InterpreterError>,
    pub(super) streamed_text: String,
    pub(super) deferred: Vec<Observation>,
}

pub(super) fn run_with_agent_events<M, R>(
    agent: &mut CodingAgent<M>,
    cancellation: Arc<AtomicBool>,
    paths: FilePaths,
    emit: &mut dyn FnMut(InterpreterEvent),
    output: &mut Vec<RecordedOutput>,
    mut checkpoint: impl FnMut(&RuntimeCheckpoint) -> Result<(), InterpreterError>,
    operation: impl FnOnce(
        &mut CodingAgent<M>,
        &mut dyn CodingAgentEventSink,
    ) -> Result<R, CodingAgentError>
    + Send,
) -> AgentRun<R>
where
    M: ConversationModel,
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
                    checkpoint: candidate,
                    acknowledgement,
                }) => {
                    let result = checkpoint(&candidate).map_err(checkpoint_error);
                    let _result = acknowledgement.send(result);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => events.tick(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        worker
            .join()
            .map_err(|_panic| {
                InterpreterError::from(crate::transcript::SessionError::io(
                    "agent execution worker panicked",
                ))
            })?
            .map_err(InterpreterError::Agent)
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
    use crate::capability::{CapabilityErrorCode, ToolId, ToolInvocation};

    use super::*;

    #[test]
    fn successful_capability_completion_finishes_its_running_activity() {
        let mut emitted = Vec::new();
        let mut output = Vec::new();
        {
            let mut emit = |event| emitted.push(event);
            let mut events = BackendAgentEvents::new(&mut emit, &mut output, FilePaths::new());
            events.handle(CodingAgentEvent::CapabilityStarted(ToolInvocation::new(
                ToolId::new("project.lookup_ticket"),
                serde_json::json!({}),
            )));
            events.handle(CodingAgentEvent::CapabilityFinished { error: None });
        }

        let mut finished = false;
        let mut action_finished = None;
        for event in &emitted {
            match event {
                InterpreterEvent::ActivityFinished(InterpreterActivity {
                    kind: ActivityKind::Running,
                    elapsed_millis: _elapsed_millis,
                }) => finished = true,
                InterpreterEvent::ActionFinished(summary) => {
                    action_finished = Some(summary.clone())
                }
                InterpreterEvent::TurnStarted { turn: _, input: _ }
                | InterpreterEvent::AssistantText(_)
                | InterpreterEvent::AssistantDelta(_)
                | InterpreterEvent::ShellCommand(_)
                | InterpreterEvent::CommandResult(_)
                | InterpreterEvent::Activity(_)
                | InterpreterEvent::ActivityFinished(_)
                | InterpreterEvent::TurnFinished {
                    turn: _,
                    outcome: _,
                    steps: _,
                    elapsed_millis: _,
                }
                | InterpreterEvent::FileEdited(_)
                | InterpreterEvent::Status(_)
                | InterpreterEvent::ActionStarted(_)
                | InterpreterEvent::Inspection(_)
                | InterpreterEvent::Notice(_)
                | InterpreterEvent::Error(_) => {}
            }
        }
        assert!(finished);
        assert_eq!(
            action_finished,
            Some(ActionSummary::Capability {
                tool: String::from("project.lookup_ticket"),
            })
        );
        assert_eq!(
            output,
            vec![RecordedOutput::ActionStarted(ActionSummary::Capability {
                tool: String::from("project.lookup_ticket"),
            })]
        );
    }

    #[test]
    fn failed_capability_completion_keeps_durable_evidence() {
        let mut emitted = Vec::new();
        let mut output = Vec::new();
        {
            let mut emit = |event| emitted.push(event);
            let mut events = BackendAgentEvents::new(&mut emit, &mut output, FilePaths::new());
            events.handle(CodingAgentEvent::CapabilityStarted(ToolInvocation::new(
                ToolId::new("project.lookup_ticket"),
                serde_json::json!({}),
            )));
            events.handle(CodingAgentEvent::CapabilityFinished {
                error: Some(CapabilityErrorCode::Io),
            });
        }

        assert_eq!(
            output,
            vec![
                RecordedOutput::ActionStarted(ActionSummary::Capability {
                    tool: String::from("project.lookup_ticket"),
                }),
                RecordedOutput::Error(String::from("capability failed (Io)")),
            ]
        );
        let mut error = None;
        let mut finished = None;
        let mut action_finished = false;
        for (index, event) in emitted.iter().enumerate() {
            match event {
                InterpreterEvent::Error(message) if message == "capability failed (Io)" => {
                    error = Some(index);
                }
                InterpreterEvent::ActivityFinished(InterpreterActivity {
                    kind: ActivityKind::Running,
                    elapsed_millis: _elapsed_millis,
                }) => finished = Some(index),
                InterpreterEvent::ActionFinished(_summary) => action_finished = true,
                InterpreterEvent::TurnStarted { turn: _, input: _ }
                | InterpreterEvent::AssistantText(_)
                | InterpreterEvent::AssistantDelta(_)
                | InterpreterEvent::ShellCommand(_)
                | InterpreterEvent::CommandResult(_)
                | InterpreterEvent::Activity(_)
                | InterpreterEvent::ActivityFinished(_)
                | InterpreterEvent::TurnFinished {
                    turn: _,
                    outcome: _,
                    steps: _,
                    elapsed_millis: _,
                }
                | InterpreterEvent::FileEdited(_)
                | InterpreterEvent::Status(_)
                | InterpreterEvent::ActionStarted(_)
                | InterpreterEvent::Inspection(_)
                | InterpreterEvent::Notice(_)
                | InterpreterEvent::Error(_) => {}
            }
        }
        assert!(error.unwrap() < finished.unwrap());
        assert!(!action_finished);
    }
}
