//! Durable orchestration events and deterministic session projections.

use std::collections::BTreeMap;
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
    /// Advances the monotonically increasing model-turn number.
    TurnStarted(usize),
    /// Changes the interactive lifecycle state.
    StateChanged(AgentState),
    /// Records one exact discovered and selected skill catalog.
    SkillCatalogObserved(SkillCatalogSnapshot),
    /// Records one immutable skill activation.
    SkillActivated(SkillActivation),
    /// Records one exact read-only skill resource input.
    SkillResourceRead(SkillResourceRead),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistedEffectPhase {
    Planned,
    Started,
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PersistedProjectionFact {
    AttemptPrepared {
        id: ModelAttemptId,
        turn: usize,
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
        phase: PersistedEffectPhase,
    },
    ContextTransformed {
        source: ConversationCursor,
        replacement: Conversation,
    },
    MessageAppended(ConversationMessage),
    KnowledgeObserved(Observation),
    UserActionRecorded,
    TurnStarted(usize),
    StateChanged(AgentState),
    SkillCatalogObserved,
    SkillActivated(SkillActivation),
    SkillResourceRead(SkillResourceRead),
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
    turns: usize,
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
    turn: usize,
    state: AgentState,
    attempt_number: usize,
    attempts: Vec<AttemptRecord>,
    calls: BTreeMap<String, AcceptedCall>,
    effects: BTreeMap<EffectId, EffectPhase>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttemptRecord {
    id: ModelAttemptId,
    turn: usize,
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
    fn new(turn: usize, state: AgentState) -> Self {
        Self {
            turn,
            state,
            attempt_number: 0,
            attempts: Vec::new(),
            calls: BTreeMap::new(),
            effects: BTreeMap::new(),
        }
    }

    fn apply(&mut self, event: &SessionEvent) -> Result<(), ConversationError> {
        match event {
            SessionEvent::ModelAttemptPrepared(attempt) => self.prepare_attempt(attempt),
            SessionEvent::ModelOutputReceived(output) => self.receive_output(output),
            SessionEvent::ModelAttemptFailed(failure) => self.fail_attempt(failure),
            SessionEvent::ModelResponded(response) => self.accept_response(response),
            SessionEvent::ActionExecuted(execution) => self.execute_call(execution),
            SessionEvent::EffectRecorded(effect) => self.apply_effect(effect),
            SessionEvent::MessageAppended(ConversationMessage::Assistant(_message)) => Err(
                causality_error("assistant messages require an accepted model response"),
            ),
            SessionEvent::MessageAppended(ConversationMessage::ToolResult(result)) => {
                self.settle_call(result.tool_call_id())
            }
            SessionEvent::MessageAppended(ConversationMessage::User(_message)) => {
                if self.state != AgentState::AwaitingUser {
                    return Err(causality_error(
                        "user messages require an agent awaiting user input",
                    ));
                }
                Ok(())
            }
            SessionEvent::ContextTransformed(_transform) => Ok(()),
            SessionEvent::KnowledgeObserved(_observation) => Ok(()),
            SessionEvent::UserActionRecorded(_action) => Ok(()),
            SessionEvent::SkillCatalogObserved(_catalog) => Ok(()),
            SessionEvent::SkillActivated(_activation) => Ok(()),
            SessionEvent::SkillResourceRead(_resource) => Ok(()),
            SessionEvent::TurnStarted(turn) => self.start_turn(*turn),
            SessionEvent::StateChanged(state) => self.change_state(*state),
        }
    }

    fn apply_persisted(&mut self, fact: &PersistedProjectionFact) -> Result<(), ConversationError> {
        match fact {
            PersistedProjectionFact::AttemptPrepared { id, turn, number } => {
                self.prepare_attempt_record(id, *turn, *number)
            }
            PersistedProjectionFact::OutputReceived { id, attempt_id } => {
                self.receive_output_record(id, attempt_id)
            }
            PersistedProjectionFact::AttemptFailed {
                attempt_id,
                output_id,
            } => self.fail_attempt_record(attempt_id, output_id.as_ref()),
            PersistedProjectionFact::Responded {
                attempt_id,
                output_id,
                message,
            } => self.accept_response_record(attempt_id, output_id, message),
            PersistedProjectionFact::ActionExecuted {
                attempt_id,
                tool_call_id,
                trim: _trim,
            } => self.execute_call_record(attempt_id, tool_call_id),
            PersistedProjectionFact::Effect { id, phase } => {
                self.apply_persisted_effect(id, *phase)
            }
            PersistedProjectionFact::MessageAppended(ConversationMessage::Assistant(_message)) => {
                Err(causality_error(
                    "assistant messages require an accepted model response",
                ))
            }
            PersistedProjectionFact::MessageAppended(ConversationMessage::ToolResult(result)) => {
                self.settle_call(result.tool_call_id())
            }
            PersistedProjectionFact::MessageAppended(ConversationMessage::User(_message)) => {
                if self.state != AgentState::AwaitingUser {
                    return Err(causality_error(
                        "user messages require an agent awaiting user input",
                    ));
                }
                Ok(())
            }
            PersistedProjectionFact::ContextTransformed { .. }
            | PersistedProjectionFact::KnowledgeObserved(_)
            | PersistedProjectionFact::UserActionRecorded
            | PersistedProjectionFact::SkillCatalogObserved
            | PersistedProjectionFact::SkillActivated(_)
            | PersistedProjectionFact::SkillResourceRead(_) => Ok(()),
            PersistedProjectionFact::TurnStarted(turn) => self.start_turn(*turn),
            PersistedProjectionFact::StateChanged(state) => self.change_state(*state),
        }
    }

    fn start_turn(&mut self, turn: usize) -> Result<(), ConversationError> {
        if turn <= self.turn {
            return Err(causality_error(format!(
                "turn {turn} does not advance beyond {}",
                self.turn
            )));
        }
        if self.state != AgentState::Running {
            return Err(causality_error(format!(
                "turn {turn} cannot start while the agent is {:?}",
                self.state
            )));
        }
        if self.has_unanswered_attempt() {
            return Err(causality_error(
                "a new turn cannot start while an attempt is unanswered",
            ));
        }
        if self.has_pending_call() {
            return Err(causality_error(
                "a new turn cannot start while an accepted call is unsettled",
            ));
        }
        self.turn = turn;
        self.attempt_number = 0;
        Ok(())
    }

    fn change_state(&mut self, state: AgentState) -> Result<(), ConversationError> {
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

    fn prepare_attempt(&mut self, attempt: &ModelAttempt) -> Result<(), ConversationError> {
        self.prepare_attempt_record(attempt.id(), attempt.turn, attempt.number)
    }

    fn prepare_attempt_record(
        &mut self,
        id: &ModelAttemptId,
        turn: usize,
        number: usize,
    ) -> Result<(), ConversationError> {
        if self.state != AgentState::Running {
            return Err(causality_error("model attempts require a running agent"));
        }
        if turn != self.turn {
            return Err(causality_error(format!(
                "attempt turn {} does not match current turn {}",
                turn, self.turn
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
                "an accepted response already completed the current turn",
            ));
        }
        self.attempts.push(AttemptRecord {
            id: id.clone(),
            turn,
            phase: AttemptPhase::Prepared,
            output_id: None,
        });
        self.attempt_number = number;
        Ok(())
    }

    fn receive_output(&mut self, output: &ModelOutputRecord) -> Result<(), ConversationError> {
        self.receive_output_record(output.id(), &output.attempt_id)
    }

    fn receive_output_record(
        &mut self,
        output_id: &ModelOutputId,
        attempt_id: &ModelAttemptId,
    ) -> Result<(), ConversationError> {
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

    fn fail_attempt(&mut self, failure: &ModelFailure) -> Result<(), ConversationError> {
        self.fail_attempt_record(&failure.attempt_id, failure.output_id.as_ref())
    }

    fn fail_attempt_record(
        &mut self,
        attempt_id: &ModelAttemptId,
        output_id: Option<&ModelOutputId>,
    ) -> Result<(), ConversationError> {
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

    fn accept_response(&mut self, response: &ModelResponse) -> Result<(), ConversationError> {
        self.accept_response_record(&response.attempt_id, &response.output_id, &response.message)
    }

    fn accept_response_record(
        &mut self,
        attempt_id: &ModelAttemptId,
        output_id: &ModelOutputId,
        message: &AssistantMessage,
    ) -> Result<(), ConversationError> {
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
    ) -> Result<&AttemptRecord, ConversationError> {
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
    ) -> Result<&mut AttemptRecord, ConversationError> {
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

    fn execute_call(&mut self, execution: &ActionExecution) -> Result<(), ConversationError> {
        self.execute_call_record(&execution.attempt_id, &execution.tool_call_id)
    }

    fn execute_call_record(
        &mut self,
        attempt_id: &ModelAttemptId,
        tool_call_id: &str,
    ) -> Result<(), ConversationError> {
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

    fn settle_call(&mut self, id: &str) -> Result<(), ConversationError> {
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

    fn apply_effect(&mut self, effect: &EffectEvent) -> Result<(), ConversationError> {
        match effect {
            EffectEvent::Planned {
                id,
                target: _target,
                retry_policy: _retry_policy,
            } => {
                if self.effects.contains_key(id) {
                    return Err(causality_error(format!(
                        "effect {} is already recorded",
                        id.as_str()
                    )));
                }
                self.effects.insert(id.clone(), EffectPhase::Planned);
                Ok(())
            }
            EffectEvent::Started { id } => self.advance_effect(id, EffectPhase::Planned),
            EffectEvent::Completed {
                id,
                outcome: _outcome,
            } => self.advance_effect(id, EffectPhase::Started),
            EffectEvent::Failed { id, error: _error } => {
                self.advance_effect(id, EffectPhase::Started)
            }
            EffectEvent::Ambiguous { id } => self.advance_effect(id, EffectPhase::Started),
        }
    }

    fn apply_persisted_effect(
        &mut self,
        id: &EffectId,
        phase: PersistedEffectPhase,
    ) -> Result<(), ConversationError> {
        match phase {
            PersistedEffectPhase::Planned => {
                if self.effects.contains_key(id) {
                    return Err(causality_error(format!(
                        "effect {} is already recorded",
                        id.as_str()
                    )));
                }
                self.effects.insert(id.clone(), EffectPhase::Planned);
                Ok(())
            }
            PersistedEffectPhase::Started => self.advance_effect(id, EffectPhase::Planned),
            PersistedEffectPhase::Terminal => self.advance_effect(id, EffectPhase::Started),
        }
    }

    fn advance_effect(
        &mut self,
        id: &EffectId,
        expected: EffectPhase,
    ) -> Result<(), ConversationError> {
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
            if attempt.turn == self.turn && attempt.phase == AttemptPhase::Responded {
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

fn causality_error(message: impl Into<String>) -> ConversationError {
    ConversationError::CausalityViolation {
        message: message.into(),
    }
}

impl SessionProjection {
    /// Creates a projection from its complete component state.
    #[must_use]
    pub fn from_parts(
        conversation: Conversation,
        knowledge: KnowledgeState,
        user_actions: Vec<UserActionTrace>,
        turns: usize,
        state: AgentState,
    ) -> Self {
        let conversation = Arc::new(conversation);
        Self {
            model_conversation: Arc::clone(&conversation),
            conversation,
            knowledge,
            user_actions,
            turns,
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
            replay: ReplayValidator::new(turns, state),
        }
    }

    /// Replays events over an existing projection base.
    ///
    /// # Errors
    ///
    /// Returns a conversation protocol error if an appended message is illegal
    /// for the preceding projected conversation.
    pub fn replay(base: Self, events: &[SessionEvent]) -> Result<Self, ConversationError> {
        let mut projection = base;
        for event in events {
            projection.apply(event)?;
        }
        Ok(projection)
    }

    /// Applies one event using no external effects.
    ///
    /// # Errors
    ///
    /// Returns a conversation protocol error if a message cannot extend the
    /// current transcript.
    pub fn apply(&mut self, event: &SessionEvent) -> Result<(), ConversationError> {
        self.apply_with_retention(event, ProjectionRetention::Retained)
    }

    fn apply_released(&mut self, event: &SessionEvent) -> Result<(), ConversationError> {
        self.apply_with_retention(event, ProjectionRetention::Released)
    }

    pub(crate) fn apply_persisted_fact(
        &mut self,
        fact: &PersistedProjectionFact,
    ) -> Result<(), ConversationError> {
        let mut replay = self.replay.clone();
        replay.apply_persisted(fact)?;
        match fact {
            PersistedProjectionFact::SkillCatalogObserved
            | PersistedProjectionFact::AttemptPrepared { .. }
            | PersistedProjectionFact::OutputReceived { .. }
            | PersistedProjectionFact::AttemptFailed { .. }
            | PersistedProjectionFact::Effect { .. }
            | PersistedProjectionFact::UserActionRecorded => {}
            PersistedProjectionFact::SkillActivated(activation) => {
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
            PersistedProjectionFact::SkillResourceRead(resource) => {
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
            PersistedProjectionFact::Responded { message, .. } => {
                self.append_message(&ConversationMessage::Assistant(message.clone()))?;
            }
            PersistedProjectionFact::ActionExecuted {
                tool_call_id, trim, ..
            } => self.structural_trim.record_persisted(tool_call_id, *trim),
            PersistedProjectionFact::ContextTransformed {
                source,
                replacement,
            } => {
                let expected = self.model_conversation.cursor();
                if expected != *source {
                    return Err(ConversationError::ContextTransformSourceMismatch {
                        expected: expected.chain_digest().to_owned(),
                        actual: source.chain_digest().to_owned(),
                    });
                }
                self.model_conversation = Arc::new(replacement.clone());
            }
            PersistedProjectionFact::MessageAppended(message) => self.append_message(message)?,
            PersistedProjectionFact::KnowledgeObserved(observation) => {
                self.knowledge.apply(observation);
            }
            PersistedProjectionFact::TurnStarted(turn) => self.turns = *turn,
            PersistedProjectionFact::StateChanged(state) => self.state = *state,
        }
        self.replay = replay;
        Ok(())
    }

    fn apply_with_retention(
        &mut self,
        event: &SessionEvent,
        retention: ProjectionRetention,
    ) -> Result<(), ConversationError> {
        let mut replay = self.replay.clone();
        replay.apply(event)?;
        let result = match event {
            SessionEvent::SkillCatalogObserved(_catalog) => Ok(()),
            SessionEvent::SkillActivated(activation) => {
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
                Ok(())
            }
            SessionEvent::SkillResourceRead(resource) => {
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
                Ok(())
            }
            SessionEvent::ModelAttemptPrepared(attempt) => {
                if retention == ProjectionRetention::Retained {
                    self.attempts.push(attempt.clone());
                }
                Ok(())
            }
            SessionEvent::ModelOutputReceived(output) => {
                if retention == ProjectionRetention::Retained {
                    self.outputs.push(output.clone());
                }
                Ok(())
            }
            SessionEvent::ModelAttemptFailed(failure) => {
                if retention == ProjectionRetention::Retained {
                    self.failures.push(failure.clone());
                }
                Ok(())
            }
            SessionEvent::ModelResponded(response) => {
                self.append_message(&ConversationMessage::Assistant(response.message.clone()))?;
                if retention == ProjectionRetention::Retained {
                    self.responses.push(response.clone());
                }
                Ok(())
            }
            SessionEvent::ActionExecuted(execution) => {
                self.structural_trim.record(execution);
                if retention == ProjectionRetention::Retained {
                    self.executions.push(execution.clone());
                }
                Ok(())
            }
            SessionEvent::EffectRecorded(event) => {
                if retention == ProjectionRetention::Retained {
                    self.effect_events.push(event.clone());
                }
                Ok(())
            }
            SessionEvent::ContextTransformed(transform) => {
                let expected = self.model_conversation.cursor();
                let actual = transform.source().cursor();
                if expected != actual {
                    return Err(ConversationError::ContextTransformSourceMismatch {
                        expected: expected.chain_digest().to_owned(),
                        actual: actual.chain_digest().to_owned(),
                    });
                }
                self.model_conversation = Arc::new(transform.replacement().clone());
                if retention == ProjectionRetention::Retained {
                    self.context_transforms.push(transform.clone());
                }
                Ok(())
            }
            SessionEvent::MessageAppended(message) => {
                self.append_message(message)?;
                Ok(())
            }
            SessionEvent::KnowledgeObserved(observation) => {
                self.knowledge.apply(observation);
                Ok(())
            }
            SessionEvent::UserActionRecorded(action) => {
                if retention == ProjectionRetention::Retained {
                    self.user_actions.push(action.clone());
                }
                Ok(())
            }
            SessionEvent::TurnStarted(turn) => {
                self.turns = *turn;
                Ok(())
            }
            SessionEvent::StateChanged(state) => {
                self.state = *state;
                Ok(())
            }
        };
        result?;
        self.replay = replay;
        Ok(())
    }

    fn append_message(&mut self, message: &ConversationMessage) -> Result<(), ConversationError> {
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

    /// Returns the latest projected model-turn number.
    #[must_use]
    pub const fn turns(&self) -> usize {
        self.turns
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

    /// Returns effects that started without a terminal fact.
    #[must_use]
    pub fn interrupted_effects(&self) -> Vec<EffectId> {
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
                SessionEvent::TurnStarted(_turn) => {}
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

    pub(crate) fn apply_persisted(
        &mut self,
        events: &[SessionEvent],
    ) -> Result<(), ConversationError> {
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
        facts: &[PersistedProjectionFact],
    ) -> Result<(), ConversationError> {
        debug_assert!(self.tail.is_empty());
        let Some(base) = self.base.checked_add(facts.len()) else {
            return Err(causality_error("session-event cursor overflow"));
        };
        let mut projection = self.projection.clone();
        for fact in facts {
            projection.apply_persisted_fact(fact)?;
        }
        self.projection = projection;
        self.base = base;
        Ok(())
    }

    pub(crate) fn prepare_checkpoint(
        &self,
        events: Vec<SessionEvent>,
    ) -> Result<RuntimeCheckpoint, ConversationError> {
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

    pub(crate) fn record_batch(
        &mut self,
        events: Vec<SessionEvent>,
    ) -> Result<(), ConversationError> {
        self.validate_append(&events)?;
        self.apply_validated(events);
        Ok(())
    }

    pub(crate) fn record(&mut self, event: SessionEvent) -> Result<(), ConversationError> {
        self.projection.apply(&event)?;
        self.tail.push(event);
        Ok(())
    }

    pub(crate) fn record_infallible(&mut self, event: SessionEvent) {
        self.record(event)
            .expect("non-conversation session events cannot violate the protocol");
    }

    fn validate_append(&self, events: &[SessionEvent]) -> Result<(), ConversationError> {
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
            SessionEvent::TurnStarted(1),
            SessionEvent::StateChanged(AgentState::AwaitingUser),
        ];

        let first = SessionProjection::replay(base.clone(), &events).expect("first replay");
        let second = SessionProjection::replay(base, &events).expect("second replay");
        assert_eq!(first, second);
        assert_eq!(first.conversation().messages().len(), 1);
        assert_eq!(first.turns(), 1);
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
                SessionEvent::TurnStarted(1),
            ])
            .unwrap();

        assert_eq!(checkpoint.base_cursor(), 0);
        assert_eq!(checkpoint.events().len(), 3);
        assert_eq!(journal.cursor(), 1);
        assert_eq!(journal.projection().state(), AgentState::AwaitingUser);
        assert_eq!(journal.projection().turns(), 0);

        journal.apply_checkpoint(checkpoint);

        assert_eq!(journal.cursor(), 3);
        assert_eq!(journal.projection().state(), AgentState::Running);
        assert_eq!(journal.projection().turns(), 1);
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
                SessionEvent::TurnStarted(1),
                SessionEvent::StateChanged(AgentState::AwaitingUser),
            ])
            .unwrap();
        let mut facts = SessionJournal::new(projection);
        facts
            .apply_persisted_facts(&[
                PersistedProjectionFact::SkillCatalogObserved,
                PersistedProjectionFact::MessageAppended(ConversationMessage::User(
                    UserMessage::new("hello"),
                )),
                PersistedProjectionFact::StateChanged(AgentState::Running),
                PersistedProjectionFact::TurnStarted(1),
                PersistedProjectionFact::StateChanged(AgentState::AwaitingUser),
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
            PersistedProjectionFact::MessageAppended(ConversationMessage::User(UserMessage::new(
                "hello",
            ))),
            PersistedProjectionFact::MessageAppended(ConversationMessage::ToolResult(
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
