//! Durable orchestration events and deterministic session projections.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::effect::{EffectEvent, EffectId};
use crate::provider::conversation::{
    AssistantMessage, Conversation, ConversationCursor, ConversationError, ConversationMessage,
};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::Observation;
use crate::skill::{SkillActivation, SkillCatalogSnapshot, SkillManifest, SkillResourceRead};

use super::agent::{AgentState, UserActionTrace};
use super::context::{ContextTransform, StructuralTrimAction, StructuralTrimState};
use super::trajectory::{
    ActionExecution, ModelAttempt, ModelAttemptId, ModelFailure, ModelOutputId, ModelOutputRecord,
    ModelResponse,
};

/// One durable fact in agent-session order.
///
/// Events contain provider-neutral values. Persistence may independently
/// content-address their payloads, while this vocabulary owns sequencing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum SessionEvent {
    /// Records one exact model attempt before provider dispatch.
    ModelAttemptPrepared(ModelAttempt),
    /// Records provider output before runtime acceptance or projection.
    ModelOutputReceived(ModelOutputRecord),
    /// Records a model attempt that did not yield an accepted response.
    ModelAttemptFailed(ModelFailure),
    /// Accepts one assistant response and appends its message atomically.
    ModelResponded(ModelResponse),
    /// Records one semantic action executed for a correlated model tool call.
    ActionExecuted(ActionExecution),
    /// Records one fact in an external effect lifecycle.
    EffectRecorded(EffectEvent),
    /// Replaces only the model-visible context and retains its exact source.
    ContextTransformed(ContextTransform),
    /// Appends one protocol-checked conversation message.
    MessageAppended(ConversationMessage),
    /// Applies one authoritative observation to semantic knowledge.
    KnowledgeObserved(Observation),
    /// Records one explicit action initiated outside model generation.
    UserActionRecorded(UserActionTrace),
    /// Advances the monotonically increasing model-step number.
    StepStarted(usize),
    /// Changes the interactive lifecycle state.
    StateChanged(AgentState),
    /// Records one exact discovered and selected skill catalog.
    SkillCatalogObserved(SkillCatalogSnapshot),
    /// Records one immutable skill activation.
    SkillActivated(SkillActivation),
    /// Records one exact read-only skill resource input.
    SkillResourceRead(SkillResourceRead),
}

/// Classifies one effect lifecycle event by the transition it records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EffectTransition {
    Planned,
    Started,
    Terminal,
}

/// The single projection input derived from a full event or a compact replay.
///
/// Persistence hydrates facts without decoding request and response bodies;
/// live events convert into the same shape, so replay validation and state
/// updates have exactly one implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProjectionFact {
    AttemptPrepared {
        id: ModelAttemptId,
        step: usize,
        number: usize,
    },
    OutputReceived {
        id: ModelOutputId,
        attempt_id: ModelAttemptId,
    },
    AttemptFailed {
        attempt_id: ModelAttemptId,
        output_id: Option<ModelOutputId>,
    },
    Responded {
        attempt_id: ModelAttemptId,
        output_id: ModelOutputId,
        message: AssistantMessage,
    },
    ActionExecuted {
        attempt_id: ModelAttemptId,
        tool_call_id: String,
        trim: StructuralTrimAction,
    },
    Effect {
        id: EffectId,
        transition: EffectTransition,
    },
    ContextTransformed {
        source: ConversationCursor,
        replacement: Conversation,
    },
    MessageAppended(ConversationMessage),
    KnowledgeObserved(Observation),
    UserActionRecorded,
    StepStarted(usize),
    StateChanged(AgentState),
    SkillCatalogObserved,
    SkillActivated(SkillActivation),
    SkillResourceRead(SkillResourceRead),
}

impl From<&SessionEvent> for ProjectionFact {
    fn from(event: &SessionEvent) -> Self {
        match event {
            SessionEvent::ModelAttemptPrepared(attempt) => Self::AttemptPrepared {
                id: attempt.id().clone(),
                step: attempt.step,
                number: attempt.number,
            },
            SessionEvent::ModelOutputReceived(output) => Self::OutputReceived {
                id: output.id().clone(),
                attempt_id: output.attempt_id.clone(),
            },
            SessionEvent::ModelAttemptFailed(failure) => Self::AttemptFailed {
                attempt_id: failure.attempt_id.clone(),
                output_id: failure.output_id.clone(),
            },
            SessionEvent::ModelResponded(response) => Self::Responded {
                attempt_id: response.attempt_id.clone(),
                output_id: response.output_id.clone(),
                message: response.message.clone(),
            },
            SessionEvent::ActionExecuted(execution) => Self::ActionExecuted {
                attempt_id: execution.attempt_id.clone(),
                tool_call_id: execution.tool_call_id.clone(),
                trim: StructuralTrimAction::from(&execution.action),
            },
            SessionEvent::EffectRecorded(effect) => Self::Effect {
                id: effect.id().clone(),
                transition: EffectTransition::from(effect),
            },
            SessionEvent::ContextTransformed(transform) => Self::ContextTransformed {
                source: transform.source().cursor(),
                replacement: transform.replacement().clone(),
            },
            SessionEvent::MessageAppended(message) => Self::MessageAppended(message.clone()),
            SessionEvent::KnowledgeObserved(observation) => {
                Self::KnowledgeObserved(observation.clone())
            }
            SessionEvent::UserActionRecorded(_action) => Self::UserActionRecorded,
            SessionEvent::StepStarted(turn) => Self::StepStarted(*turn),
            SessionEvent::StateChanged(state) => Self::StateChanged(*state),
            SessionEvent::SkillCatalogObserved(_catalog) => Self::SkillCatalogObserved,
            SessionEvent::SkillActivated(activation) => Self::SkillActivated(activation.clone()),
            SessionEvent::SkillResourceRead(resource) => Self::SkillResourceRead(resource.clone()),
        }
    }
}

impl From<&EffectEvent> for EffectTransition {
    fn from(effect: &EffectEvent) -> Self {
        match effect {
            EffectEvent::Planned {
                id: _id,
                target: _target,
                retry_policy: _retry_policy,
            } => Self::Planned,
            EffectEvent::Started { id: _id } => Self::Started,
            EffectEvent::Completed { id: _, outcome: _ }
            | EffectEvent::Failed { id: _, error: _ }
            | EffectEvent::Ambiguous { id: _ } => Self::Terminal,
        }
    }
}

/// Holds one complete unpersisted journal prefix proposed for durable recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCheckpoint {
    base_cursor: usize,
    events: Vec<SessionEvent>,
}

impl RuntimeCheckpoint {
    pub(crate) fn new(base_cursor: usize, events: Vec<SessionEvent>) -> Self {
        Self {
            base_cursor,
            events,
        }
    }

    /// Returns the absolute cursor immediately before the retained event tail.
    #[must_use]
    pub const fn base_cursor(&self) -> usize {
        self.base_cursor
    }

    /// Returns the complete ordered event tail after the base cursor.
    #[must_use]
    pub fn events(&self) -> &[SessionEvent] {
        &self.events
    }
}

/// Disposable state derived from an ordered [`SessionEvent`] stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionProjection {
    conversation: Arc<Conversation>,
    model_conversation: Arc<Conversation>,
    knowledge: KnowledgeState,
    user_actions: Vec<UserActionTrace>,
    steps: usize,
    state: AgentState,
    attempts: Vec<ModelAttempt>,
    outputs: Vec<ModelOutputRecord>,
    failures: Vec<ModelFailure>,
    responses: Vec<ModelResponse>,
    executions: Vec<ActionExecution>,
    effect_events: Vec<EffectEvent>,
    context_transforms: Vec<ContextTransform>,
    active_skills: Vec<SkillManifest>,
    skill_resource_reads: Vec<SkillResourceRead>,
    structural_trim: StructuralTrimState,
    replay: ReplayValidator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectionRetention {
    Retained,
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplayValidator {
    step: usize,
    state: AgentState,
    attempt_number: usize,
    attempts: Vec<AttemptRecord>,
    calls: BTreeMap<String, AcceptedCall>,
    effects: BTreeMap<EffectId, EffectPhase>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttemptRecord {
    id: ModelAttemptId,
    step: usize,
    phase: AttemptPhase,
    output_id: Option<ModelOutputId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptPhase {
    Prepared,
    OutputReceived,
    Responded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AcceptedCall {
    attempt_id: ModelAttemptId,
    tool_name: String,
    phase: AcceptedCallPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcceptedCallPhase {
    Pending,
    Executed,
    Settled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EffectPhase {
    Planned,
    Started,
    Terminal,
}

impl ReplayValidator {
    fn new(step: usize, state: AgentState) -> Self {
        Self {
            step,
            state,
            attempt_number: 0,
            attempts: Vec::new(),
            calls: BTreeMap::new(),
            effects: BTreeMap::new(),
        }
    }

    fn apply(&mut self, fact: &ProjectionFact) -> Result<(), JournalError> {
        match fact {
            ProjectionFact::AttemptPrepared { id, step, number } => {
                self.prepare_attempt(id, *step, *number)
            }
            ProjectionFact::OutputReceived { id, attempt_id } => {
                self.receive_output(id, attempt_id)
            }
            ProjectionFact::AttemptFailed {
                attempt_id,
                output_id,
            } => self.fail_attempt(attempt_id, output_id.as_ref()),
            ProjectionFact::Responded {
                attempt_id,
                output_id,
                message,
            } => self.accept_response(attempt_id, output_id, message),
            ProjectionFact::ActionExecuted {
                attempt_id,
                tool_call_id,
                trim: _trim,
            } => self.execute_call(attempt_id, tool_call_id),
            ProjectionFact::Effect { id, transition } => self.apply_effect(id, *transition),
            ProjectionFact::MessageAppended(ConversationMessage::Assistant(_message)) => Err(
                causality_error("assistant messages require an accepted model response"),
            ),
            ProjectionFact::MessageAppended(ConversationMessage::ToolResult(result)) => {
                self.settle_call(result.tool_call_id())
            }
            ProjectionFact::MessageAppended(ConversationMessage::User(_message)) => {
                if self.state != AgentState::AwaitingUser {
                    return Err(causality_error(
                        "user messages require an agent awaiting user input",
                    ));
                }
                Ok(())
            }
            ProjectionFact::ContextTransformed { .. }
            | ProjectionFact::KnowledgeObserved(_)
            | ProjectionFact::UserActionRecorded
            | ProjectionFact::SkillCatalogObserved
            | ProjectionFact::SkillActivated(_)
            | ProjectionFact::SkillResourceRead(_) => Ok(()),
            ProjectionFact::StepStarted(step) => self.start_step(*step),
            ProjectionFact::StateChanged(state) => self.change_state(*state),
        }
    }

    fn start_step(&mut self, step: usize) -> Result<(), JournalError> {
        if step <= self.step {
            return Err(causality_error(format!(
                "step {step} does not advance beyond {}",
                self.step
            )));
        }
        if self.state != AgentState::Running {
            return Err(causality_error(format!(
                "step {step} cannot start while the agent is {:?}",
                self.state
            )));
        }
        if self.has_unanswered_attempt() {
            return Err(causality_error(
                "a new step cannot start while an attempt is unanswered",
            ));
        }
        if self.has_pending_call() {
            return Err(causality_error(
                "a new step cannot start while an accepted call is unsettled",
            ));
        }
        self.step = step;
        self.attempt_number = 0;
        Ok(())
    }

    fn change_state(&mut self, state: AgentState) -> Result<(), JournalError> {
        if state == self.state {
            return Err(causality_error(format!("agent state is already {state:?}")));
        }
        if state == AgentState::AwaitingUser && self.has_unanswered_attempt() {
            return Err(causality_error(
                "the agent cannot await the user while an attempt is unanswered",
            ));
        }
        if state == AgentState::AwaitingUser && self.has_pending_call() {
            return Err(causality_error(
                "the agent cannot await the user while an accepted call is unsettled",
            ));
        }
        self.state = state;
        Ok(())
    }

    fn prepare_attempt(
        &mut self,
        id: &ModelAttemptId,
        step: usize,
        number: usize,
    ) -> Result<(), JournalError> {
        if self.state != AgentState::Running {
            return Err(causality_error("model attempts require a running agent"));
        }
        if step != self.step {
            return Err(causality_error(format!(
                "attempt step {} does not match current step {}",
                step, self.step
            )));
        }
        let Some(expected_number) = self.attempt_number.checked_add(1) else {
            return Err(causality_error("attempt number overflow"));
        };
        if number != expected_number {
            return Err(causality_error(format!(
                "attempt number {} does not follow {}",
                number, self.attempt_number
            )));
        }
        if self.has_unanswered_attempt() {
            return Err(causality_error(
                "a model attempt is already awaiting an outcome",
            ));
        }
        if self.has_responded_attempt() {
            return Err(causality_error(
                "an accepted response already completed the current step",
            ));
        }
        self.attempts.push(AttemptRecord {
            id: id.clone(),
            step,
            phase: AttemptPhase::Prepared,
            output_id: None,
        });
        self.attempt_number = number;
        Ok(())
    }

    fn receive_output(
        &mut self,
        output_id: &ModelOutputId,
        attempt_id: &ModelAttemptId,
    ) -> Result<(), JournalError> {
        let attempt = self.active_attempt_mut(attempt_id, "output")?;
        if attempt.phase != AttemptPhase::Prepared {
            return Err(causality_error(format!(
                "attempt {} cannot receive output after {:?}",
                attempt_id.as_str(),
                attempt.phase
            )));
        }
        attempt.phase = AttemptPhase::OutputReceived;
        attempt.output_id = Some(output_id.clone());
        Ok(())
    }

    fn fail_attempt(
        &mut self,
        attempt_id: &ModelAttemptId,
        output_id: Option<&ModelOutputId>,
    ) -> Result<(), JournalError> {
        let attempt = self.active_attempt_mut(attempt_id, "failure")?;
        let valid = match (output_id, attempt.phase) {
            (None, AttemptPhase::Prepared) => true,
            (Some(output_id), AttemptPhase::OutputReceived) => {
                attempt.output_id.as_ref() == Some(output_id)
            }
            (None, AttemptPhase::OutputReceived)
            | (None, AttemptPhase::Responded)
            | (None, AttemptPhase::Failed)
            | (Some(_), AttemptPhase::Prepared)
            | (Some(_), AttemptPhase::Responded)
            | (Some(_), AttemptPhase::Failed) => false,
        };
        if !valid {
            return Err(causality_error(format!(
                "attempt {} cannot fail after {:?}",
                attempt_id.as_str(),
                attempt.phase
            )));
        }
        attempt.phase = AttemptPhase::Failed;
        Ok(())
    }

    fn accept_response(
        &mut self,
        attempt_id: &ModelAttemptId,
        output_id: &ModelOutputId,
        message: &AssistantMessage,
    ) -> Result<(), JournalError> {
        let attempt = self.active_attempt(attempt_id, "response")?;
        if attempt.phase != AttemptPhase::OutputReceived
            || attempt.output_id.as_ref() != Some(output_id)
        {
            return Err(causality_error(format!(
                "attempt {} cannot respond after {:?}",
                attempt_id.as_str(),
                attempt.phase
            )));
        }
        for call in message.tool_calls() {
            if self.calls.contains_key(call.id()) {
                return Err(causality_error(format!(
                    "accepted call {} is duplicated",
                    call.id()
                )));
            }
        }
        let attempt = self.active_attempt_mut(attempt_id, "response")?;
        attempt.phase = AttemptPhase::Responded;
        for call in message.tool_calls() {
            self.calls.insert(
                call.id().to_owned(),
                AcceptedCall {
                    attempt_id: attempt_id.clone(),
                    tool_name: call.name().to_owned(),
                    phase: AcceptedCallPhase::Pending,
                },
            );
        }
        Ok(())
    }

    fn active_attempt(
        &self,
        id: &ModelAttemptId,
        fact: &str,
    ) -> Result<&AttemptRecord, JournalError> {
        let Some(attempt) = self.attempts.last() else {
            return Err(causality_error(format!(
                "{fact} references unknown attempt {}",
                id.as_str()
            )));
        };
        if &attempt.id != id {
            return Err(causality_error(format!(
                "{fact} references inactive attempt {}",
                id.as_str()
            )));
        }
        Ok(attempt)
    }

    fn active_attempt_mut(
        &mut self,
        id: &ModelAttemptId,
        fact: &str,
    ) -> Result<&mut AttemptRecord, JournalError> {
        let Some(attempt) = self.attempts.last_mut() else {
            return Err(causality_error(format!(
                "{fact} references unknown attempt {}",
                id.as_str()
            )));
        };
        if &attempt.id != id {
            return Err(causality_error(format!(
                "{fact} references inactive attempt {}",
                id.as_str()
            )));
        }
        Ok(attempt)
    }

    fn execute_call(
        &mut self,
        attempt_id: &ModelAttemptId,
        tool_call_id: &str,
    ) -> Result<(), JournalError> {
        let Some(call) = self.calls.get_mut(tool_call_id) else {
            return Err(causality_error(format!(
                "execution references unknown accepted call {}",
                tool_call_id
            )));
        };
        if &call.attempt_id != attempt_id {
            return Err(causality_error(format!(
                "execution call {} belongs to a different attempt",
                tool_call_id
            )));
        }
        if call.phase != AcceptedCallPhase::Pending {
            return Err(causality_error(format!(
                "accepted call {} cannot execute after {:?}",
                tool_call_id, call.phase
            )));
        }
        call.phase = AcceptedCallPhase::Executed;
        Ok(())
    }

    fn settle_call(&mut self, id: &str) -> Result<(), JournalError> {
        let Some(call) = self.calls.get_mut(id) else {
            return Err(causality_error(format!(
                "tool result references unknown accepted call {id}"
            )));
        };
        match call.phase {
            AcceptedCallPhase::Pending | AcceptedCallPhase::Executed => {
                call.phase = AcceptedCallPhase::Settled;
                Ok(())
            }
            AcceptedCallPhase::Settled => Err(causality_error(format!(
                "accepted call {id} is already settled"
            ))),
        }
    }

    fn apply_effect(
        &mut self,
        id: &EffectId,
        transition: EffectTransition,
    ) -> Result<(), JournalError> {
        match transition {
            EffectTransition::Planned => {
                if self.effects.contains_key(id) {
                    return Err(causality_error(format!(
                        "effect {} is already recorded",
                        id.as_str()
                    )));
                }
                self.effects.insert(id.clone(), EffectPhase::Planned);
                Ok(())
            }
            EffectTransition::Started => self.advance_effect(id, EffectPhase::Planned),
            EffectTransition::Terminal => self.advance_effect(id, EffectPhase::Started),
        }
    }

    fn advance_effect(&mut self, id: &EffectId, expected: EffectPhase) -> Result<(), JournalError> {
        let Some(phase) = self.effects.get_mut(id) else {
            return Err(causality_error(format!(
                "effect {} has no planned transition",
                id.as_str()
            )));
        };
        if *phase != expected {
            return Err(causality_error(format!(
                "effect {} is {:?}, expected {:?}",
                id.as_str(),
                *phase,
                expected
            )));
        }
        *phase = match expected {
            EffectPhase::Planned => EffectPhase::Started,
            EffectPhase::Started => EffectPhase::Terminal,
            EffectPhase::Terminal => {
                return Err(causality_error(format!(
                    "effect {} is already terminal",
                    id.as_str()
                )));
            }
        };
        Ok(())
    }

    fn has_unanswered_attempt(&self) -> bool {
        for attempt in &self.attempts {
            if attempt.phase == AttemptPhase::Prepared
                || attempt.phase == AttemptPhase::OutputReceived
            {
                return true;
            }
        }
        false
    }

    fn has_responded_attempt(&self) -> bool {
        for attempt in &self.attempts {
            if attempt.step == self.step && attempt.phase == AttemptPhase::Responded {
                return true;
            }
        }
        false
    }

    fn has_pending_call(&self) -> bool {
        for AcceptedCall {
            attempt_id: _attempt_id,
            tool_name: _tool_name,
            phase,
        } in self.calls.values()
        {
            if *phase != AcceptedCallPhase::Settled {
                return true;
            }
        }
        false
    }

    fn interrupted_attempts(&self) -> Vec<(ModelAttemptId, Option<ModelOutputId>)> {
        let mut interrupted = Vec::new();
        for attempt in &self.attempts {
            if attempt.phase == AttemptPhase::Prepared
                || attempt.phase == AttemptPhase::OutputReceived
            {
                interrupted.push((attempt.id.clone(), attempt.output_id.clone()));
            }
        }
        interrupted
    }

    fn pending_calls(&self) -> Vec<(String, String)> {
        let mut pending = Vec::new();
        for (id, call) in &self.calls {
            if call.phase != AcceptedCallPhase::Settled {
                pending.push((id.clone(), call.tool_name.clone()));
            }
        }
        pending
    }

    fn interrupted_effects(&self) -> Vec<EffectId> {
        let mut interrupted = Vec::new();
        for (id, phase) in &self.effects {
            if *phase == EffectPhase::Started {
                interrupted.push(id.clone());
            }
        }
        interrupted
    }
}

fn causality_error(message: impl Into<String>) -> JournalError {
    JournalError::Causality(message.into())
}

/// Reports why an event could not be appended to the session journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalError {
    /// The appended message violates the conversation protocol.
    Conversation(ConversationError),
    /// The event contradicts the causal order of earlier journal facts.
    Causality(String),
}

impl fmt::Display for JournalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conversation(error) => error.fmt(formatter),
            Self::Causality(message) => write!(formatter, "journal causality violated: {message}"),
        }
    }
}

impl Error for JournalError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Conversation(error) => Some(error),
            Self::Causality(_message) => None,
        }
    }
}

impl From<ConversationError> for JournalError {
    fn from(error: ConversationError) -> Self {
        Self::Conversation(error)
    }
}

impl SessionProjection {
    /// Creates the projection of a session with no recorded events.
    #[must_use]
    pub fn empty() -> Self {
        Self::from_parts(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        )
    }

    pub(crate) fn from_parts(
        conversation: Conversation,
        knowledge: KnowledgeState,
        user_actions: Vec<UserActionTrace>,
        steps: usize,
        state: AgentState,
    ) -> Self {
        let conversation = Arc::new(conversation);
        Self {
            model_conversation: Arc::clone(&conversation),
            conversation,
            knowledge,
            user_actions,
            steps,
            state,
            attempts: Vec::new(),
            outputs: Vec::new(),
            failures: Vec::new(),
            responses: Vec::new(),
            executions: Vec::new(),
            effect_events: Vec::new(),
            context_transforms: Vec::new(),
            active_skills: Vec::new(),
            skill_resource_reads: Vec::new(),
            structural_trim: StructuralTrimState::default(),
            replay: ReplayValidator::new(steps, state),
        }
    }

    /// Applies one event using no external effects.
    ///
    /// # Errors
    ///
    /// Returns a conversation protocol error if a message cannot extend the
    /// current transcript.
    pub fn apply(&mut self, event: &SessionEvent) -> Result<(), JournalError> {
        self.apply_with_retention(event, ProjectionRetention::Retained)
    }

    fn apply_released(&mut self, event: &SessionEvent) -> Result<(), JournalError> {
        self.apply_with_retention(event, ProjectionRetention::Released)
    }

    /// Applies one projection fact without retaining inspection history.
    pub(crate) fn apply_fact(&mut self, fact: &ProjectionFact) -> Result<(), JournalError> {
        let mut replay = self.replay.clone();
        replay.apply(fact)?;
        match fact {
            ProjectionFact::SkillCatalogObserved
            | ProjectionFact::AttemptPrepared { .. }
            | ProjectionFact::OutputReceived { .. }
            | ProjectionFact::AttemptFailed { .. }
            | ProjectionFact::Effect { .. }
            | ProjectionFact::UserActionRecorded => {}
            ProjectionFact::SkillActivated(activation) => {
                let mut active = false;
                for manifest in &self.active_skills {
                    if manifest.name == activation.manifest.name {
                        active = true;
                        break;
                    }
                }
                if !active {
                    self.active_skills.push(activation.manifest.clone());
                }
            }
            ProjectionFact::SkillResourceRead(resource) => {
                let mut replaced = false;
                for current in &mut self.skill_resource_reads {
                    if current.skill == resource.skill && current.path == resource.path {
                        *current = resource.clone();
                        replaced = true;
                        break;
                    }
                }
                if !replaced {
                    self.skill_resource_reads.push(resource.clone());
                }
            }
            ProjectionFact::Responded { message, .. } => {
                self.append_message(&ConversationMessage::Assistant(message.clone()))?;
            }
            ProjectionFact::ActionExecuted {
                tool_call_id, trim, ..
            } => self.structural_trim.record(tool_call_id, *trim),
            ProjectionFact::ContextTransformed {
                source,
                replacement,
            } => {
                let expected = self.model_conversation.cursor();
                if expected != *source {
                    return Err(JournalError::Conversation(
                        ConversationError::ContextTransformSourceMismatch {
                            expected: expected.chain_digest().to_owned(),
                            actual: source.chain_digest().to_owned(),
                        },
                    ));
                }
                self.model_conversation = Arc::new(replacement.clone());
            }
            ProjectionFact::MessageAppended(message) => self.append_message(message)?,
            ProjectionFact::KnowledgeObserved(observation) => {
                self.knowledge.apply(observation);
            }
            ProjectionFact::StepStarted(step) => self.steps = *step,
            ProjectionFact::StateChanged(state) => self.state = *state,
        }
        self.replay = replay;
        Ok(())
    }

    fn apply_with_retention(
        &mut self,
        event: &SessionEvent,
        retention: ProjectionRetention,
    ) -> Result<(), JournalError> {
        self.apply_fact(&ProjectionFact::from(event))?;
        if retention == ProjectionRetention::Retained {
            self.retain(event);
        }
        Ok(())
    }

    fn retain(&mut self, event: &SessionEvent) {
        match event {
            SessionEvent::ModelAttemptPrepared(attempt) => self.attempts.push(attempt.clone()),
            SessionEvent::ModelOutputReceived(output) => self.outputs.push(output.clone()),
            SessionEvent::ModelAttemptFailed(failure) => self.failures.push(failure.clone()),
            SessionEvent::ModelResponded(response) => self.responses.push(response.clone()),
            SessionEvent::ActionExecuted(execution) => self.executions.push(execution.clone()),
            SessionEvent::EffectRecorded(effect) => self.effect_events.push(effect.clone()),
            SessionEvent::ContextTransformed(transform) => {
                self.context_transforms.push(transform.clone());
            }
            SessionEvent::UserActionRecorded(action) => self.user_actions.push(action.clone()),
            SessionEvent::MessageAppended(_)
            | SessionEvent::KnowledgeObserved(_)
            | SessionEvent::StepStarted(_)
            | SessionEvent::StateChanged(_)
            | SessionEvent::SkillCatalogObserved(_)
            | SessionEvent::SkillActivated(_)
            | SessionEvent::SkillResourceRead(_) => {}
        }
    }

    fn append_message(&mut self, message: &ConversationMessage) -> Result<(), JournalError> {
        if Arc::ptr_eq(&self.conversation, &self.model_conversation) {
            self.conversation.validate_push(message)?;
            Arc::make_mut(&mut self.conversation).append_validated(message.clone());
            self.model_conversation = Arc::clone(&self.conversation);
            return Ok(());
        }
        self.conversation.validate_push(message)?;
        self.model_conversation.validate_push(message)?;
        Arc::make_mut(&mut self.conversation).append_validated(message.clone());
        Arc::make_mut(&mut self.model_conversation).append_validated(message.clone());
        Ok(())
    }

    /// Returns the projected provider-neutral conversation.
    #[must_use]
    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Returns the transformed conversation supplied to the next model attempt.
    #[must_use]
    pub fn model_conversation(&self) -> &Conversation {
        &self.model_conversation
    }

    /// Returns the projected semantic knowledge.
    #[must_use]
    pub const fn knowledge(&self) -> &KnowledgeState {
        &self.knowledge
    }

    /// Returns retained projected explicit user actions.
    #[must_use]
    pub fn user_actions(&self) -> &[UserActionTrace] {
        &self.user_actions
    }

    /// Returns the latest projected model-step number.
    #[must_use]
    pub const fn steps(&self) -> usize {
        self.steps
    }

    /// Returns the projected interactive lifecycle state.
    #[must_use]
    pub const fn state(&self) -> AgentState {
        self.state
    }

    /// Returns retained exact model attempts in preparation order.
    #[must_use]
    pub fn attempts(&self) -> &[ModelAttempt] {
        &self.attempts
    }

    /// Returns retained exact provider outputs in receipt order.
    #[must_use]
    pub fn outputs(&self) -> &[ModelOutputRecord] {
        &self.outputs
    }

    /// Returns retained model attempts that did not yield accepted responses.
    #[must_use]
    pub fn failures(&self) -> &[ModelFailure] {
        &self.failures
    }

    /// Returns retained accepted model responses in session order.
    #[must_use]
    pub fn responses(&self) -> &[ModelResponse] {
        &self.responses
    }

    /// Returns retained lowered model actions in execution order.
    #[must_use]
    pub fn executions(&self) -> &[ActionExecution] {
        &self.executions
    }

    /// Returns retained durable external-effect facts in lifecycle order.
    #[must_use]
    pub fn effect_events(&self) -> &[EffectEvent] {
        &self.effect_events
    }

    /// Returns retained model-context replacements in application order.
    #[must_use]
    pub fn context_transforms(&self) -> &[ContextTransform] {
        &self.context_transforms
    }

    /// Returns immutable active manifests in activation order.
    #[must_use]
    pub fn active_skills(&self) -> &[SkillManifest] {
        &self.active_skills
    }

    /// Returns exact skill resource results in read order.
    #[must_use]
    pub fn skill_resource_reads(&self) -> &[SkillResourceRead] {
        &self.skill_resource_reads
    }

    pub(crate) const fn structural_trim_state(&self) -> &StructuralTrimState {
        &self.structural_trim
    }

    pub(crate) fn interrupted_effects(&self) -> Vec<EffectId> {
        self.replay.interrupted_effects()
    }

    pub(crate) fn interrupted_attempts(&self) -> Vec<(ModelAttemptId, Option<ModelOutputId>)> {
        self.replay.interrupted_attempts()
    }

    pub(crate) fn pending_calls(&self) -> Vec<(String, String)> {
        self.replay.pending_calls()
    }

    fn release(&mut self, events: &[SessionEvent]) {
        let mut attempts = 0;
        let mut outputs = 0;
        let mut failures = 0;
        let mut responses = 0;
        let mut executions = 0;
        let mut effect_events = 0;
        let mut context_transforms = 0;
        let mut user_actions = 0;
        for event in events {
            match event {
                SessionEvent::ModelAttemptPrepared(_attempt) => attempts += 1,
                SessionEvent::ModelOutputReceived(_output) => outputs += 1,
                SessionEvent::ModelAttemptFailed(_failure) => failures += 1,
                SessionEvent::ModelResponded(_response) => responses += 1,
                SessionEvent::ActionExecuted(_execution) => executions += 1,
                SessionEvent::EffectRecorded(_event) => effect_events += 1,
                SessionEvent::ContextTransformed(_transform) => context_transforms += 1,
                SessionEvent::UserActionRecorded(_action) => user_actions += 1,
                SessionEvent::MessageAppended(_message) => {}
                SessionEvent::KnowledgeObserved(_observation) => {}
                SessionEvent::StepStarted(_turn) => {}
                SessionEvent::StateChanged(_state) => {}
                SessionEvent::SkillCatalogObserved(_catalog) => {}
                SessionEvent::SkillActivated(_activation) => {}
                SessionEvent::SkillResourceRead(_resource) => {}
            }
        }
        discard_prefix(&mut self.attempts, attempts);
        discard_prefix(&mut self.outputs, outputs);
        discard_prefix(&mut self.failures, failures);
        discard_prefix(&mut self.responses, responses);
        discard_prefix(&mut self.executions, executions);
        discard_prefix(&mut self.effect_events, effect_events);
        discard_prefix(&mut self.context_transforms, context_transforms);
        discard_prefix(&mut self.user_actions, user_actions);
    }
}

fn discard_prefix<T>(values: &mut Vec<T>, count: usize) {
    assert!(
        count <= values.len(),
        "released event facts must be retained in projection order"
    );
    values.drain(..count);
}

/// An event journal with a replaceable projection cache.
pub(crate) struct SessionJournal {
    base: usize,
    tail: Vec<SessionEvent>,
    projection: SessionProjection,
}

impl SessionJournal {
    pub(crate) fn new(projection: SessionProjection) -> Self {
        Self {
            base: 0,
            tail: Vec::new(),
            projection,
        }
    }

    pub(crate) const fn projection(&self) -> &SessionProjection {
        &self.projection
    }

    pub(crate) fn events(&self) -> &[SessionEvent] {
        &self.tail
    }

    pub(crate) fn cursor(&self) -> usize {
        self.base
            .checked_add(self.tail.len())
            .expect("session-event cursor must fit in usize")
    }

    pub(crate) fn events_since(&self, cursor: usize) -> Option<&[SessionEvent]> {
        let offset = cursor.checked_sub(self.base)?;
        self.tail.get(offset..)
    }

    pub(crate) fn release(&mut self, up_to: usize) -> bool {
        let Some(count) = up_to.checked_sub(self.base) else {
            return false;
        };
        if count > self.tail.len() {
            return false;
        }
        self.projection.release(&self.tail[..count]);
        self.tail.drain(..count);
        self.base = up_to;
        true
    }

    pub(crate) fn apply_persisted(&mut self, events: &[SessionEvent]) -> Result<(), JournalError> {
        debug_assert!(self.tail.is_empty());
        let Some(base) = self.base.checked_add(events.len()) else {
            return Err(causality_error("session-event cursor overflow"));
        };
        let mut projection = self.projection.clone();
        for event in events {
            projection.apply_released(event)?;
        }
        self.projection = projection;
        self.base = base;
        Ok(())
    }

    pub(crate) fn apply_persisted_facts(
        &mut self,
        facts: &[ProjectionFact],
    ) -> Result<(), JournalError> {
        debug_assert!(self.tail.is_empty());
        let Some(base) = self.base.checked_add(facts.len()) else {
            return Err(causality_error("session-event cursor overflow"));
        };
        let mut projection = self.projection.clone();
        for fact in facts {
            projection.apply_fact(fact)?;
        }
        self.projection = projection;
        self.base = base;
        Ok(())
    }

    pub(crate) fn prepare_checkpoint(
        &self,
        events: Vec<SessionEvent>,
    ) -> Result<RuntimeCheckpoint, JournalError> {
        self.validate_append(&events)?;
        let mut candidate = Vec::with_capacity(self.tail.len().saturating_add(events.len()));
        candidate.extend_from_slice(&self.tail);
        candidate.extend(events);
        Ok(RuntimeCheckpoint::new(self.base, candidate))
    }

    pub(crate) fn apply_checkpoint(&mut self, mut checkpoint: RuntimeCheckpoint) {
        assert_eq!(
            checkpoint.base_cursor, self.base,
            "checkpoint base must match the live journal"
        );
        assert!(
            checkpoint.events.starts_with(&self.tail),
            "checkpoint prefix must match the live journal"
        );
        let events = checkpoint.events.split_off(self.tail.len());
        self.apply_validated(events);
    }

    pub(crate) fn record_batch(&mut self, events: Vec<SessionEvent>) -> Result<(), JournalError> {
        self.validate_append(&events)?;
        self.apply_validated(events);
        Ok(())
    }

    pub(crate) fn record(&mut self, event: SessionEvent) -> Result<(), JournalError> {
        self.projection.apply(&event)?;
        self.tail.push(event);
        Ok(())
    }

    /// Records an event the replay validator accepts unconditionally.
    ///
    /// Only knowledge, user-action, and skill facts qualify: the validator
    /// never rejects them and the projection cannot fail applying them.
    pub(crate) fn record_infallible(&mut self, event: SessionEvent) {
        self.record(event)
            .expect("unconditionally accepted session events cannot violate the journal");
    }

    fn validate_append(&self, events: &[SessionEvent]) -> Result<(), JournalError> {
        let mut projection = self.projection.clone();
        for event in events {
            projection.apply(event)?;
        }
        Ok(())
    }

    fn apply_validated(&mut self, events: Vec<SessionEvent>) {
        for event in events {
            self.projection
                .apply(&event)
                .expect("validated session-event batches must apply atomically");
            self.tail.push(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::conversation::{
        AssistantMessage, ToolCall, ToolResultMessage, UserMessage,
    };
    use crate::runtime::context::ContextTransform;

    #[test]
    fn replay_is_a_pure_deterministic_projection() {
        let base = SessionProjection::from_parts(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        let events = vec![
            SessionEvent::MessageAppended(ConversationMessage::User(UserMessage::new("hello"))),
            SessionEvent::StateChanged(AgentState::Running),
            SessionEvent::StepStarted(1),
            SessionEvent::StateChanged(AgentState::AwaitingUser),
        ];

        let mut first = base.clone();
        let mut second = base;
        for event in &events {
            first.apply(event).expect("first replay");
            second.apply(event).expect("second replay");
        }
        assert_eq!(first, second);
        assert_eq!(first.conversation().messages().len(), 1);
        assert_eq!(first.steps(), 1);
        assert_eq!(first.state(), AgentState::AwaitingUser);
    }

    #[test]
    fn canonical_and_model_conversations_share_until_the_first_transform() {
        let mut projection = SessionProjection::from_parts(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        assert!(std::ptr::eq(
            projection.conversation(),
            projection.model_conversation()
        ));

        projection
            .apply(&SessionEvent::MessageAppended(ConversationMessage::User(
                UserMessage::new("hello"),
            )))
            .unwrap();
        assert!(std::ptr::eq(
            projection.conversation(),
            projection.model_conversation()
        ));

        let transform = ContextTransform::new(
            "test-compaction",
            "v1",
            projection.model_conversation().clone(),
            Conversation::new("compacted task").unwrap(),
        );
        projection
            .apply(&SessionEvent::ContextTransformed(transform))
            .unwrap();
        assert!(!std::ptr::eq(
            projection.conversation(),
            projection.model_conversation()
        ));
    }

    #[test]
    fn runtime_checkpoint_contains_the_complete_candidate_tail_before_local_apply() {
        let projection = SessionProjection::from_parts(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        let mut journal = SessionJournal::new(projection);
        journal
            .record(SessionEvent::MessageAppended(ConversationMessage::User(
                UserMessage::new("hello"),
            )))
            .unwrap();
        let checkpoint = journal
            .prepare_checkpoint(vec![
                SessionEvent::StateChanged(AgentState::Running),
                SessionEvent::StepStarted(1),
            ])
            .unwrap();

        assert_eq!(checkpoint.base_cursor(), 0);
        assert_eq!(checkpoint.events().len(), 3);
        assert_eq!(journal.cursor(), 1);
        assert_eq!(journal.projection().state(), AgentState::AwaitingUser);
        assert_eq!(journal.projection().steps(), 0);

        journal.apply_checkpoint(checkpoint);

        assert_eq!(journal.cursor(), 3);
        assert_eq!(journal.projection().state(), AgentState::Running);
        assert_eq!(journal.projection().steps(), 1);
    }

    #[test]
    fn invalid_late_batch_event_does_not_partially_mutate_the_journal() {
        let projection = SessionProjection::from_parts(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        let mut journal = SessionJournal::new(projection);
        let projection = journal.projection.clone();
        let tail = journal.tail.clone();
        let base = journal.base;
        let cursor = journal.cursor();
        let events = vec![
            SessionEvent::MessageAppended(ConversationMessage::User(UserMessage::new("hello"))),
            SessionEvent::MessageAppended(ConversationMessage::ToolResult(
                ToolResultMessage::success("missing", "read", "contents"),
            )),
        ];

        assert!(journal.record_batch(events).is_err());
        assert_eq!(journal.projection, projection);
        assert_eq!(journal.tail, tail);
        assert_eq!(journal.base, base);
        assert_eq!(journal.cursor(), cursor);
    }

    #[test]
    fn invalid_late_persisted_event_does_not_mutate_projection_or_cursor() {
        let projection = SessionProjection::from_parts(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        let mut journal = SessionJournal::new(projection);
        let projection = journal.projection.clone();
        let tail = journal.tail.clone();
        let base = journal.base;
        let cursor = journal.cursor();
        let events = vec![
            SessionEvent::MessageAppended(ConversationMessage::User(UserMessage::new("hello"))),
            SessionEvent::MessageAppended(ConversationMessage::ToolResult(
                ToolResultMessage::success("missing", "read", "contents"),
            )),
        ];

        assert!(journal.apply_persisted(&events).is_err());
        assert_eq!(journal.projection, projection);
        assert_eq!(journal.tail, tail);
        assert_eq!(journal.base, base);
        assert_eq!(journal.cursor(), cursor);
    }

    #[test]
    fn persisted_facts_match_released_event_projection_and_advance_each_wrapper() {
        let projection = SessionProjection::from_parts(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        let mut events = SessionJournal::new(projection.clone());
        events
            .apply_persisted(&[
                SessionEvent::SkillCatalogObserved(SkillCatalogSnapshot::empty()),
                SessionEvent::MessageAppended(ConversationMessage::User(UserMessage::new("hello"))),
                SessionEvent::StateChanged(AgentState::Running),
                SessionEvent::StepStarted(1),
                SessionEvent::StateChanged(AgentState::AwaitingUser),
            ])
            .unwrap();
        let mut facts = SessionJournal::new(projection);
        facts
            .apply_persisted_facts(&[
                ProjectionFact::SkillCatalogObserved,
                ProjectionFact::MessageAppended(ConversationMessage::User(UserMessage::new(
                    "hello",
                ))),
                ProjectionFact::StateChanged(AgentState::Running),
                ProjectionFact::StepStarted(1),
                ProjectionFact::StateChanged(AgentState::AwaitingUser),
            ])
            .unwrap();

        assert_eq!(facts.projection(), events.projection());
        assert_eq!(facts.cursor(), 5);
        assert!(facts.events().is_empty());
    }

    #[test]
    fn invalid_late_persisted_fact_does_not_mutate_projection_or_cursor() {
        let projection = SessionProjection::from_parts(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        let mut journal = SessionJournal::new(projection);
        let projection = journal.projection.clone();
        let cursor = journal.cursor();
        let facts = [
            ProjectionFact::MessageAppended(ConversationMessage::User(UserMessage::new("hello"))),
            ProjectionFact::MessageAppended(ConversationMessage::ToolResult(
                ToolResultMessage::success("missing", "read", "contents"),
            )),
        ];

        assert!(journal.apply_persisted_facts(&facts).is_err());
        assert_eq!(journal.projection, projection);
        assert_eq!(journal.cursor(), cursor);
    }

    #[test]
    fn transformed_context_rejection_does_not_advance_canonical_conversation() {
        let conversation = Conversation::new("original task").expect("conversation");
        let mut projection = SessionProjection::from_parts(
            conversation,
            KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        let mut replacement = Conversation::new("compacted task").expect("replacement");
        replacement
            .push_assistant(AssistantMessage::new(
                "",
                vec![ToolCall::new("model-only", "read", "{}")],
            ))
            .expect("assistant call");
        replacement
            .push_tool_result(ToolResultMessage::success("model-only", "read", "contents"))
            .expect("tool result");
        let transform = ContextTransform::new(
            "test-compaction",
            "v1",
            projection.model_conversation().clone(),
            replacement,
        );
        projection
            .apply(&SessionEvent::ContextTransformed(transform))
            .expect("transform");

        let message = AssistantMessage::new("", vec![ToolCall::new("model-only", "read", "{}")]);
        let mut canonical_candidate = projection.conversation().clone();
        canonical_candidate
            .push_assistant(message.clone())
            .expect("canonical history accepts the call");
        let canonical_before = projection.conversation().clone();
        let model_before = projection.model_conversation().clone();

        assert!(
            projection
                .apply(&SessionEvent::MessageAppended(
                    ConversationMessage::Assistant(message)
                ))
                .is_err()
        );
        assert_eq!(projection.conversation(), &canonical_before);
        assert_eq!(projection.model_conversation(), &model_before);
    }
}
