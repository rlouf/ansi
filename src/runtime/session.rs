//! Durable orchestration events and deterministic session projections.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::effect::{EffectEvent, EffectId};
use crate::provider::conversation::{Conversation, ConversationError, ConversationMessage};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::Observation;
use crate::skill::{SkillActivation, SkillCatalogSnapshot, SkillManifest, SkillResourceRead};

use super::agent::{AgentState, UserActionTrace};
use super::context::{ContextTransform, StructuralTrimState};
use super::trajectory::{ActionExecution, ModelAttempt, ModelFailure, ModelResponse};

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

/// Disposable state derived from an ordered [`SessionEvent`] stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionProjection {
    conversation: Conversation,
    model_conversation: Conversation,
    knowledge: KnowledgeState,
    user_actions: Vec<UserActionTrace>,
    turns: usize,
    state: AgentState,
    attempts: Vec<ModelAttempt>,
    failures: Vec<ModelFailure>,
    responses: Vec<ModelResponse>,
    executions: Vec<ActionExecution>,
    effect_events: Vec<EffectEvent>,
    context_transforms: Vec<ContextTransform>,
    active_skills: Vec<SkillManifest>,
    skill_resource_reads: Vec<SkillResourceRead>,
    structural_trim: StructuralTrimState,
    started_effects: BTreeSet<EffectId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectionRetention {
    Retained,
    Released,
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
        Self {
            model_conversation: conversation.clone(),
            conversation,
            knowledge,
            user_actions,
            turns,
            state,
            attempts: Vec::new(),
            failures: Vec::new(),
            responses: Vec::new(),
            executions: Vec::new(),
            effect_events: Vec::new(),
            context_transforms: Vec::new(),
            active_skills: Vec::new(),
            skill_resource_reads: Vec::new(),
            structural_trim: StructuralTrimState::default(),
            started_effects: BTreeSet::new(),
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

    fn apply_with_retention(
        &mut self,
        event: &SessionEvent,
        retention: ProjectionRetention,
    ) -> Result<(), ConversationError> {
        match event {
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
                self.skill_resource_reads.push(resource.clone());
                Ok(())
            }
            SessionEvent::ModelAttemptPrepared(attempt) => {
                if retention == ProjectionRetention::Retained {
                    self.attempts.push(attempt.clone());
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
                self.apply_effect(event);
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
                self.model_conversation = transform.replacement().clone();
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
        }
    }

    fn apply_effect(&mut self, event: &EffectEvent) {
        match event {
            EffectEvent::Planned {
                id,
                target: _target,
                retry_policy: _retry_policy,
            } => {
                self.started_effects.remove(id);
            }
            EffectEvent::Started { id } => {
                self.started_effects.insert(id.clone());
            }
            EffectEvent::Completed {
                id,
                outcome: _outcome,
            } => {
                self.started_effects.remove(id);
            }
            EffectEvent::Failed { id, error: _error } => {
                self.started_effects.remove(id);
            }
            EffectEvent::Ambiguous { id } => {
                self.started_effects.remove(id);
            }
        }
    }

    fn append_message(&mut self, message: &ConversationMessage) -> Result<(), ConversationError> {
        self.conversation.validate_push(message)?;
        self.model_conversation.validate_push(message)?;
        self.conversation.append_validated(message.clone());
        self.model_conversation.append_validated(message.clone());
        Ok(())
    }

    /// Returns the projected provider-neutral conversation.
    #[must_use]
    pub const fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Returns the transformed conversation supplied to the next model attempt.
    #[must_use]
    pub const fn model_conversation(&self) -> &Conversation {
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
        let mut interrupted = Vec::with_capacity(self.started_effects.len());
        for id in &self.started_effects {
            interrupted.push(id.clone());
        }
        interrupted
    }

    fn release(&mut self, events: &[SessionEvent]) {
        let mut attempts = 0;
        let mut failures = 0;
        let mut responses = 0;
        let mut executions = 0;
        let mut effect_events = 0;
        let mut context_transforms = 0;
        let mut user_actions = 0;
        for event in events {
            match event {
                SessionEvent::ModelAttemptPrepared(_attempt) => attempts += 1,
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
        for event in events {
            self.projection.apply_released(event)?;
            self.base = self
                .base
                .checked_add(1)
                .expect("session-event cursor must fit in usize");
        }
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

        assert_eq!(
            projection.apply(&SessionEvent::MessageAppended(
                ConversationMessage::Assistant(message)
            )),
            Err(ConversationError::DuplicateToolCallId {
                id: String::from("model-only"),
            })
        );
        assert_eq!(projection.conversation(), &canonical_before);
        assert_eq!(projection.model_conversation(), &model_before);
    }
}
