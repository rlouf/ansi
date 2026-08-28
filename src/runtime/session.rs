//! Durable orchestration events and deterministic session projections.

use serde::{Deserialize, Serialize};

use crate::effect::{EffectEvent, EffectId};
use crate::provider::conversation::{Conversation, ConversationError, ConversationMessage};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::Observation;
use crate::skill::{SkillActivation, SkillCatalogSnapshot, SkillManifest, SkillResourceRead};

use super::agent::{AgentState, UserActionTrace};
use super::context::ContextTransform;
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
    skill_catalogs: Vec<SkillCatalogSnapshot>,
    active_skills: Vec<SkillManifest>,
    skill_resource_reads: Vec<SkillResourceRead>,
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
            skill_catalogs: Vec::new(),
            active_skills: Vec::new(),
            skill_resource_reads: Vec::new(),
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
        match event {
            SessionEvent::SkillCatalogObserved(catalog) => {
                self.skill_catalogs.push(catalog.clone());
                Ok(())
            }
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
                self.attempts.push(attempt.clone());
                Ok(())
            }
            SessionEvent::ModelAttemptFailed(failure) => {
                self.failures.push(failure.clone());
                Ok(())
            }
            SessionEvent::ModelResponded(response) => {
                let mut conversation = self.conversation.clone();
                let mut model_conversation = self.model_conversation.clone();
                conversation.push_assistant(response.message.clone())?;
                model_conversation.push_assistant(response.message.clone())?;
                self.conversation = conversation;
                self.model_conversation = model_conversation;
                self.responses.push(response.clone());
                Ok(())
            }
            SessionEvent::ActionExecuted(execution) => {
                self.executions.push(execution.clone());
                Ok(())
            }
            SessionEvent::EffectRecorded(event) => {
                self.effect_events.push(event.clone());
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
                self.context_transforms.push(transform.clone());
                Ok(())
            }
            SessionEvent::MessageAppended(message) => {
                let mut conversation = self.conversation.clone();
                let mut model_conversation = self.model_conversation.clone();
                append_message(&mut conversation, message)?;
                append_message(&mut model_conversation, message)?;
                self.conversation = conversation;
                self.model_conversation = model_conversation;
                Ok(())
            }
            SessionEvent::KnowledgeObserved(observation) => {
                self.knowledge.apply(observation);
                Ok(())
            }
            SessionEvent::UserActionRecorded(action) => {
                self.user_actions.push(action.clone());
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

    /// Returns the projected explicit user actions.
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

    /// Returns exact model attempts in preparation order.
    #[must_use]
    pub fn attempts(&self) -> &[ModelAttempt] {
        &self.attempts
    }

    /// Returns model attempts that did not yield accepted responses.
    #[must_use]
    pub fn failures(&self) -> &[ModelFailure] {
        &self.failures
    }

    /// Returns accepted model responses in session order.
    #[must_use]
    pub fn responses(&self) -> &[ModelResponse] {
        &self.responses
    }

    /// Returns lowered model actions in execution order.
    #[must_use]
    pub fn executions(&self) -> &[ActionExecution] {
        &self.executions
    }

    /// Returns durable external-effect facts in lifecycle order.
    #[must_use]
    pub fn effect_events(&self) -> &[EffectEvent] {
        &self.effect_events
    }

    /// Returns model-context replacements in application order.
    #[must_use]
    pub fn context_transforms(&self) -> &[ContextTransform] {
        &self.context_transforms
    }

    /// Returns observed catalogs in durable session order.
    #[must_use]
    pub fn skill_catalogs(&self) -> &[SkillCatalogSnapshot] {
        &self.skill_catalogs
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

    /// Returns the latest observed skill catalog.
    #[must_use]
    pub fn latest_skill_catalog(&self) -> Option<&SkillCatalogSnapshot> {
        self.skill_catalogs.last()
    }
    /// Returns effects that started without a terminal fact.
    #[must_use]
    pub fn interrupted_effects(&self) -> Vec<EffectId> {
        let mut started = std::collections::BTreeMap::new();
        for event in &self.effect_events {
            match event {
                EffectEvent::Planned {
                    id,
                    target: _target,
                    retry_policy: _retry_policy,
                } => {
                    started.insert(id.clone(), false);
                }
                EffectEvent::Started { id } => {
                    started.insert(id.clone(), true);
                }
                EffectEvent::Completed {
                    id,
                    outcome: _outcome,
                } => {
                    started.insert(id.clone(), false);
                }
                EffectEvent::Failed { id, error: _error } => {
                    started.insert(id.clone(), false);
                }
                EffectEvent::Ambiguous { id } => {
                    started.insert(id.clone(), false);
                }
            }
        }
        let mut interrupted = Vec::new();
        for (id, is_started) in started {
            if is_started {
                interrupted.push(id);
            }
        }
        interrupted
    }
}

fn append_message(
    conversation: &mut Conversation,
    message: &ConversationMessage,
) -> Result<(), ConversationError> {
    match message {
        ConversationMessage::User(message) => conversation.push_user(message.clone()),
        ConversationMessage::Assistant(message) => conversation.push_assistant(message.clone()),
        ConversationMessage::ToolResult(message) => conversation.push_tool_result(message.clone()),
    }
}

/// An event journal with a replaceable projection cache.
pub(crate) struct SessionJournal {
    events: Vec<SessionEvent>,
    projection: SessionProjection,
}

impl SessionJournal {
    pub(crate) fn new(projection: SessionProjection) -> Self {
        Self {
            events: Vec::new(),
            projection,
        }
    }

    pub(crate) const fn projection(&self) -> &SessionProjection {
        &self.projection
    }

    pub(crate) fn events(&self) -> &[SessionEvent] {
        &self.events
    }

    pub(crate) fn record(&mut self, event: SessionEvent) -> Result<(), ConversationError> {
        self.projection.apply(&event)?;
        self.events.push(event);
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
    use crate::provider::conversation::UserMessage;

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
}
