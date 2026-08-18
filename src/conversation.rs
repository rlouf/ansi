//! Provider-neutral conversation messages for the interactive coding agent.
//!
//! The system prompt is intentionally kept outside the conversation. The
//! conversation contains only user turns, assistant turns, and tool results,
//! which lets adapters translate the same history to their native wire format.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

/// One user-authored turn in a coding conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserMessage {
    content: String,
}

impl UserMessage {
    /// Creates a user message without altering its text.
    #[must_use]
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
        }
    }

    /// Returns the exact user-authored text.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }
}

/// One provider-native function call emitted by the assistant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    id: String,
    name: String,
    arguments_json: String,
}

impl ToolCall {
    /// Creates a tool call while preserving the provider's argument document.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments_json: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments_json: arguments_json.into(),
        }
    }

    /// Returns the provider correlation identifier.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the requested tool name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the exact, still-untrusted JSON argument document.
    #[must_use]
    pub fn arguments_json(&self) -> &str {
        &self.arguments_json
    }
}

/// One assistant turn, optionally containing text and ordered tool calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantMessage {
    content: String,
    tool_calls: Vec<ToolCall>,
}

impl AssistantMessage {
    /// Creates an assistant turn from text and provider-native tool calls.
    #[must_use]
    pub fn new(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            content: content.into(),
            tool_calls,
        }
    }

    /// Creates a terminal assistant text turn.
    #[must_use]
    pub fn text(content: impl Into<String>) -> Self {
        Self::new(content, Vec::new())
    }

    /// Returns the exact assistant text, which may be empty for a tool turn.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Returns the ordered provider-native calls in this turn.
    #[must_use]
    pub fn tool_calls(&self) -> &[ToolCall] {
        &self.tool_calls
    }

    /// Returns whether the turn asks the harness to execute tools.
    #[must_use]
    pub fn has_tool_calls(&self) -> bool {
        !self.tool_calls.is_empty()
    }
}

/// One tool observation correlated to an assistant call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultMessage {
    tool_call_id: String,
    tool_name: String,
    content: String,
    is_error: bool,
}

impl ToolResultMessage {
    /// Creates a successful tool observation.
    #[must_use]
    pub fn success(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self::new(tool_call_id, tool_name, content, false)
    }

    /// Creates a recoverable tool error observation.
    #[must_use]
    pub fn error(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self::new(tool_call_id, tool_name, content, true)
    }

    /// Creates a tool observation with an explicit error marker.
    #[must_use]
    pub fn new(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            content: content.into(),
            is_error,
        }
    }

    /// Returns the assistant call identifier this result answers.
    #[must_use]
    pub fn tool_call_id(&self) -> &str {
        &self.tool_call_id
    }

    /// Returns the tool name copied from the correlated call.
    #[must_use]
    pub fn tool_name(&self) -> &str {
        &self.tool_name
    }

    /// Returns the exact model-visible observation text.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Returns whether execution failed in a way the model may recover from.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        self.is_error
    }
}

/// One message in the provider-neutral coding conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", content = "message", rename_all = "snake_case")]
pub enum ConversationMessage {
    /// Contains text supplied by the user.
    User(UserMessage),
    /// Contains assistant text and zero or more tool calls.
    Assistant(AssistantMessage),
    /// Contains one observation correlated to an assistant call.
    ToolResult(ToolResultMessage),
}

/// Reports an invalid transition in the conversation protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationError {
    /// Reports a conversation that does not start with a user turn.
    MustStartWithUser,
    /// Reports an empty user task or follow-up.
    EmptyUserMessage,
    /// Reports an assistant turn with neither text nor tool calls.
    EmptyAssistantMessage,
    /// Reports a new user or assistant turn before every call has a result.
    PendingToolResults,
    /// Reports a tool result when no result is currently expected.
    UnexpectedToolResult,
    /// Reports a missing call or tool name.
    EmptyToolIdentity,
    /// Reports a call identifier already used by an earlier assistant turn.
    DuplicateToolCallId {
        /// Stores the duplicated provider identifier.
        id: String,
    },
    /// Reports a result whose call identifier is not currently pending.
    UnknownToolCallId {
        /// Stores the unknown provider identifier.
        id: String,
    },
    /// Reports a result whose tool name differs from its correlated call.
    ToolNameMismatch {
        /// Stores the name requested by the assistant.
        expected: String,
        /// Stores the name attached to the result.
        actual: String,
    },
}

impl fmt::Display for ConversationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MustStartWithUser => {
                formatter.write_str("conversation must start with a user message")
            }
            Self::EmptyUserMessage => formatter.write_str("user message cannot be empty"),
            Self::EmptyAssistantMessage => {
                formatter.write_str("assistant message must contain text or a tool call")
            }
            Self::PendingToolResults => {
                formatter.write_str("all pending tool calls require results before the next turn")
            }
            Self::UnexpectedToolResult => {
                formatter.write_str("no tool result is currently expected")
            }
            Self::EmptyToolIdentity => {
                formatter.write_str("tool call identifiers and names cannot be empty")
            }
            Self::DuplicateToolCallId { id } => write!(formatter, "duplicate tool call id: {id}"),
            Self::UnknownToolCallId { id } => {
                write!(formatter, "tool result has unknown call id: {id}")
            }
            Self::ToolNameMismatch { expected, actual } => write!(
                formatter,
                "tool result name {actual} does not match requested tool {expected}"
            ),
        }
    }
}

impl Error for ConversationError {}

/// An append-only, protocol-checked coding conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conversation {
    messages: Vec<ConversationMessage>,
    #[serde(skip)]
    pending_calls: BTreeMap<String, String>,
    #[serde(skip)]
    used_call_ids: BTreeSet<String>,
}

impl Conversation {
    /// Starts a conversation with the exact user task.
    ///
    /// # Errors
    ///
    /// Returns [`ConversationError::EmptyUserMessage`] for blank task text.
    pub fn new(task: impl Into<String>) -> Result<Self, ConversationError> {
        let mut conversation = Self {
            messages: Vec::new(),
            pending_calls: BTreeMap::new(),
            used_call_ids: BTreeSet::new(),
        };
        conversation.push_user(UserMessage::new(task))?;
        Ok(conversation)
    }

    /// Replays and validates an existing message sequence.
    ///
    /// # Errors
    ///
    /// Returns the first protocol error in the supplied history.
    pub fn from_messages(
        messages: impl IntoIterator<Item = ConversationMessage>,
    ) -> Result<Self, ConversationError> {
        let mut conversation = Self {
            messages: Vec::new(),
            pending_calls: BTreeMap::new(),
            used_call_ids: BTreeSet::new(),
        };
        for message in messages {
            match message {
                ConversationMessage::User(message) => conversation.push_user(message)?,
                ConversationMessage::Assistant(message) => conversation.push_assistant(message)?,
                ConversationMessage::ToolResult(message) => {
                    conversation.push_tool_result(message)?;
                }
            }
        }
        if conversation.messages.is_empty() {
            return Err(ConversationError::MustStartWithUser);
        }
        Ok(conversation)
    }

    /// Appends a user task or follow-up when no tool results are pending.
    ///
    /// # Errors
    ///
    /// Returns an error for blank text or an interrupted tool-result sequence.
    pub fn push_user(&mut self, message: UserMessage) -> Result<(), ConversationError> {
        if message.content.trim().is_empty() {
            return Err(ConversationError::EmptyUserMessage);
        }
        if !self.pending_calls.is_empty() {
            return Err(ConversationError::PendingToolResults);
        }
        self.messages.push(ConversationMessage::User(message));
        Ok(())
    }

    /// Appends an assistant turn and opens its tool calls for correlation.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty turn, missing or repeated call identities,
    /// or an interrupted tool-result sequence.
    pub fn push_assistant(&mut self, message: AssistantMessage) -> Result<(), ConversationError> {
        if self.messages.is_empty() {
            return Err(ConversationError::MustStartWithUser);
        }
        if !self.pending_calls.is_empty() {
            return Err(ConversationError::PendingToolResults);
        }
        if message.content.trim().is_empty() && message.tool_calls.is_empty() {
            return Err(ConversationError::EmptyAssistantMessage);
        }

        let mut new_ids = BTreeSet::new();
        for call in &message.tool_calls {
            if call.id.trim().is_empty() || call.name.trim().is_empty() {
                return Err(ConversationError::EmptyToolIdentity);
            }
            if self.used_call_ids.contains(&call.id) || !new_ids.insert(call.id.clone()) {
                return Err(ConversationError::DuplicateToolCallId {
                    id: call.id.clone(),
                });
            }
        }

        for call in &message.tool_calls {
            self.pending_calls
                .insert(call.id.clone(), call.name.clone());
            self.used_call_ids.insert(call.id.clone());
        }
        self.messages.push(ConversationMessage::Assistant(message));
        Ok(())
    }

    /// Appends one result for a currently pending tool call.
    ///
    /// # Errors
    ///
    /// Returns an error when the identifier is unknown or its name does not
    /// match the assistant call.
    pub fn push_tool_result(
        &mut self,
        message: ToolResultMessage,
    ) -> Result<(), ConversationError> {
        if self.pending_calls.is_empty() {
            return Err(ConversationError::UnexpectedToolResult);
        }
        let Some(expected_name) = self.pending_calls.get(&message.tool_call_id) else {
            return Err(ConversationError::UnknownToolCallId {
                id: message.tool_call_id,
            });
        };
        if expected_name != &message.tool_name {
            return Err(ConversationError::ToolNameMismatch {
                expected: expected_name.clone(),
                actual: message.tool_name,
            });
        }
        self.pending_calls.remove(&message.tool_call_id);
        self.messages.push(ConversationMessage::ToolResult(message));
        Ok(())
    }

    /// Returns every message in append order.
    #[must_use]
    pub fn messages(&self) -> &[ConversationMessage] {
        &self.messages
    }

    /// Returns the number of tool calls still awaiting results.
    #[must_use]
    pub fn pending_tool_results(&self) -> usize {
        self.pending_calls.len()
    }

    /// Returns whether the conversation may be sent to the model.
    #[must_use]
    pub fn is_ready_for_model(&self) -> bool {
        !self.messages.is_empty() && self.pending_calls.is_empty()
    }
}

impl<'de> Deserialize<'de> for Conversation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WireConversation {
            messages: Vec<ConversationMessage>,
        }

        let wire = WireConversation::deserialize(deserializer)?;
        Self::from_messages(wire.messages).map_err(serde::de::Error::custom)
    }
}
