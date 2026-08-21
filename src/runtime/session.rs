//! Durable orchestration events and deterministic session projections.

use serde::{Deserialize, Serialize};

use crate::effect::{EffectEvent, EffectId};
use crate::provider::conversation::{Conversation, ConversationError, ConversationMessage};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::Observation;

use super::agent::{AgentState, CodingTraceEvent, UserActionTrace};
use super::trajectory::{ModelInvocation, ModelInvocationFailure, Trajectory, TurnTrace};

/// One durable fact in agent-session order.
///
/// Events contain provider-neutral values. Persistence may independently
/// content-address their payloads, while this vocabulary owns sequencing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum SessionEvent {
    /// Records one exact model invocation before provider dispatch.
    ModelInvocationPrepared(ModelInvocation),
    /// Records a prepared invocation that did not yield an accepted response.
    ModelInvocationFailed(ModelInvocationFailure),
    /// Records one fact in an external effect lifecycle.
    EffectRecorded(EffectEvent),
    /// Appends one protocol-checked conversation message.
    MessageAppended(ConversationMessage),
    /// Applies one authoritative observation to semantic knowledge.
    KnowledgeObserved(Observation),
    /// Appends one payload-light execution trace event.
    TraceAppended(CodingTraceEvent),
    /// Records one completed model turn.
    TurnRecorded(TurnTrace),
    /// Records one explicit action initiated outside model generation.
    UserActionRecorded(UserActionTrace),
    /// Advances the monotonically increasing model-turn number.
    TurnStarted(usize),
    /// Changes the interactive lifecycle state.
    StateChanged(AgentState),
}

/// Disposable state derived from an ordered [`SessionEvent`] stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionProjection {
    conversation: Conversation,
    knowledge: KnowledgeState,
    trace: Vec<CodingTraceEvent>,
    trajectory: Trajectory,
    user_actions: Vec<UserActionTrace>,
    turns: usize,
    state: AgentState,
    invocations: Vec<ModelInvocation>,
    invocation_failures: Vec<ModelInvocationFailure>,
    effect_events: Vec<EffectEvent>,
}

impl SessionProjection {
    /// Creates a projection from its complete component state.
    #[must_use]
    pub fn from_parts(
        conversation: Conversation,
        knowledge: KnowledgeState,
        trace: Vec<CodingTraceEvent>,
        trajectory: Trajectory,
        user_actions: Vec<UserActionTrace>,
        turns: usize,
        state: AgentState,
    ) -> Self {
        Self {
            conversation,
            knowledge,
            trace,
            trajectory,
            user_actions,
            turns,
            state,
            invocations: Vec::new(),
            invocation_failures: Vec::new(),
            effect_events: Vec::new(),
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
            SessionEvent::ModelInvocationPrepared(invocation) => {
                self.invocations.push(invocation.clone());
                Ok(())
            }
            SessionEvent::ModelInvocationFailed(failure) => {
                self.invocation_failures.push(failure.clone());
                Ok(())
            }
            SessionEvent::EffectRecorded(event) => {
                self.effect_events.push(event.clone());
                Ok(())
            }
            SessionEvent::MessageAppended(message) => match message {
                ConversationMessage::User(message) => self.conversation.push_user(message.clone()),
                ConversationMessage::Assistant(message) => {
                    self.conversation.push_assistant(message.clone())
                }
                ConversationMessage::ToolResult(message) => {
                    self.conversation.push_tool_result(message.clone())
                }
            },
            SessionEvent::KnowledgeObserved(observation) => {
                self.knowledge.apply(observation);
                Ok(())
            }
            SessionEvent::TraceAppended(event) => {
                self.trace.push(event.clone());
                Ok(())
            }
            SessionEvent::TurnRecorded(turn) => {
                self.trajectory.push(turn.clone());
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

    /// Returns the projected semantic knowledge.
    #[must_use]
    pub const fn knowledge(&self) -> &KnowledgeState {
        &self.knowledge
    }

    /// Returns the projected payload-light trace.
    #[must_use]
    pub fn trace(&self) -> &[CodingTraceEvent] {
        &self.trace
    }

    /// Returns the projected completed-turn trajectory.
    #[must_use]
    pub const fn trajectory(&self) -> &Trajectory {
        &self.trajectory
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

    /// Returns exact provider invocations in preparation order.
    #[must_use]
    pub fn invocations(&self) -> &[ModelInvocation] {
        &self.invocations
    }

    /// Returns prepared invocations that did not yield accepted responses.
    #[must_use]
    pub fn invocation_failures(&self) -> &[ModelInvocationFailure] {
        &self.invocation_failures
    }

    /// Returns durable external-effect facts in lifecycle order.
    #[must_use]
    pub fn effect_events(&self) -> &[EffectEvent] {
        &self.effect_events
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
                }
                | EffectEvent::Failed { id, error: _error }
                | EffectEvent::Ambiguous { id } => {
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
    use crate::provider::conversation::{AssistantMessage, UserMessage};

    #[test]
    fn replay_is_a_pure_deterministic_projection() {
        let base = SessionProjection::from_parts(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            Trajectory::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        let events = vec![
            SessionEvent::MessageAppended(ConversationMessage::User(UserMessage::new("hello"))),
            SessionEvent::StateChanged(AgentState::Running),
            SessionEvent::TurnStarted(1),
            SessionEvent::MessageAppended(ConversationMessage::Assistant(AssistantMessage::text(
                "world",
            ))),
            SessionEvent::StateChanged(AgentState::AwaitingUser),
        ];

        let first = SessionProjection::replay(base.clone(), &events).expect("first replay");
        let second = SessionProjection::replay(base, &events).expect("second replay");
        assert_eq!(first, second);
        assert_eq!(first.conversation().messages().len(), 2);
        assert_eq!(first.turns(), 1);
        assert_eq!(first.state(), AgentState::AwaitingUser);
    }
}
