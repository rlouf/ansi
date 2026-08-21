//! Durable orchestration events and deterministic session projections.

use serde::{Deserialize, Serialize};

use crate::provider::conversation::{Conversation, ConversationError, ConversationMessage};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::Observation;

use super::agent::{AgentState, CodingTraceEvent, UserActionTrace};
use super::trajectory::{Trajectory, TurnTrace};

/// One durable fact in agent-session order.
///
/// Events contain provider-neutral values. Persistence may independently
/// content-address their payloads, while this vocabulary owns sequencing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum DurableSessionEvent {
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

/// Disposable state derived from an ordered [`DurableSessionEvent`] stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionProjection {
    conversation: Conversation,
    knowledge: KnowledgeState,
    trace: Vec<CodingTraceEvent>,
    trajectory: Trajectory,
    user_actions: Vec<UserActionTrace>,
    turns: usize,
    state: AgentState,
}

impl SessionProjection {
    /// Creates a projection from a persisted checkpoint.
    #[must_use]
    pub fn from_checkpoint(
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
        }
    }

    /// Replays events over an existing checkpoint.
    ///
    /// # Errors
    ///
    /// Returns a conversation protocol error if an appended message is illegal
    /// for the preceding projected conversation.
    pub fn replay(
        checkpoint: Self,
        events: &[DurableSessionEvent],
    ) -> Result<Self, ConversationError> {
        let mut projection = checkpoint;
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
    pub fn apply(&mut self, event: &DurableSessionEvent) -> Result<(), ConversationError> {
        match event {
            DurableSessionEvent::MessageAppended(message) => match message {
                ConversationMessage::User(message) => self.conversation.push_user(message.clone()),
                ConversationMessage::Assistant(message) => {
                    self.conversation.push_assistant(message.clone())
                }
                ConversationMessage::ToolResult(message) => {
                    self.conversation.push_tool_result(message.clone())
                }
            },
            DurableSessionEvent::KnowledgeObserved(observation) => {
                self.knowledge.apply(observation);
                Ok(())
            }
            DurableSessionEvent::TraceAppended(event) => {
                self.trace.push(event.clone());
                Ok(())
            }
            DurableSessionEvent::TurnRecorded(turn) => {
                self.trajectory.push(turn.clone());
                Ok(())
            }
            DurableSessionEvent::UserActionRecorded(action) => {
                self.user_actions.push(action.clone());
                Ok(())
            }
            DurableSessionEvent::TurnStarted(turn) => {
                self.turns = *turn;
                Ok(())
            }
            DurableSessionEvent::StateChanged(state) => {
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
}

/// An event journal with a replaceable projection cache.
pub(crate) struct SessionJournal {
    events: Vec<DurableSessionEvent>,
    projection: SessionProjection,
}

impl SessionJournal {
    pub(crate) fn from_checkpoint(projection: SessionProjection) -> Self {
        Self {
            events: Vec::new(),
            projection,
        }
    }

    pub(crate) const fn projection(&self) -> &SessionProjection {
        &self.projection
    }

    pub(crate) fn events(&self) -> &[DurableSessionEvent] {
        &self.events
    }

    pub(crate) fn record(&mut self, event: DurableSessionEvent) -> Result<(), ConversationError> {
        self.projection.apply(&event)?;
        self.events.push(event);
        Ok(())
    }

    pub(crate) fn record_infallible(&mut self, event: DurableSessionEvent) {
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
        let checkpoint = SessionProjection::from_checkpoint(
            Conversation::empty(),
            KnowledgeState::new(),
            Vec::new(),
            Trajectory::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        let events = vec![
            DurableSessionEvent::MessageAppended(ConversationMessage::User(UserMessage::new(
                "hello",
            ))),
            DurableSessionEvent::StateChanged(AgentState::Running),
            DurableSessionEvent::TurnStarted(1),
            DurableSessionEvent::MessageAppended(ConversationMessage::Assistant(
                AssistantMessage::text("world"),
            )),
            DurableSessionEvent::StateChanged(AgentState::AwaitingUser),
        ];

        let first = SessionProjection::replay(checkpoint.clone(), &events).expect("first replay");
        let second = SessionProjection::replay(checkpoint, &events).expect("second replay");
        assert_eq!(first, second);
        assert_eq!(first.conversation().messages().len(), 2);
        assert_eq!(first.turns(), 1);
        assert_eq!(first.state(), AgentState::AwaitingUser);
    }
}
