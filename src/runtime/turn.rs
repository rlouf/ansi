//! Defines the transport-neutral boundary for one prepared model attempt.

use serde::{Deserialize, Serialize};

use crate::provider::model::{
    CancellationToken, ConversationModel, ConversationModelOutput, ModelError, ModelEventSink,
};
use crate::runtime::trajectory::{InvocationId, ModelInvocation};

/// Contains every addressed input required to execute one model attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnInvocation {
    invocation: ModelInvocation,
}

impl TurnInvocation {
    /// Creates a transportable turn from one prepared model invocation.
    #[must_use]
    pub const fn new(invocation: ModelInvocation) -> Self {
        Self { invocation }
    }

    /// Returns the exact prepared model invocation.
    #[must_use]
    pub const fn invocation(&self) -> &ModelInvocation {
        &self.invocation
    }
}

/// Stores a serializable provider failure independently of transport libraries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum TurnFailure {
    /// Reports a request or response transport failure.
    Transport(String),
    /// Reports a non-success provider response.
    HttpStatus {
        /// Stores the returned status code.
        status: u16,
        /// Stores a provider request ID when available.
        request_id: Option<String>,
        /// Stores bounded provider diagnostics.
        message: String,
    },
    /// Reports a response body larger than the configured limit.
    ResponseTooLarge(u64),
    /// Reports malformed provider output.
    MalformedResponse(String),
    /// Reports provider output that violates conversation semantics.
    InvalidResponse(String),
    /// Reports cooperative cancellation.
    Cancelled,
}

impl From<ModelError> for TurnFailure {
    fn from(error: ModelError) -> Self {
        match error {
            ModelError::Transport { message } => Self::Transport(message),
            ModelError::HttpStatus {
                status,
                request_id,
                message,
            } => Self::HttpStatus {
                status,
                request_id,
                message,
            },
            ModelError::ResponseTooLarge { limit } => Self::ResponseTooLarge(limit),
            ModelError::MalformedResponse { message } => Self::MalformedResponse(message),
            ModelError::InvalidResponse { message } => Self::InvalidResponse(message),
            ModelError::Cancelled => Self::Cancelled,
        }
    }
}

impl From<TurnFailure> for ModelError {
    fn from(error: TurnFailure) -> Self {
        match error {
            TurnFailure::Transport(message) => Self::Transport { message },
            TurnFailure::HttpStatus {
                status,
                request_id,
                message,
            } => Self::HttpStatus {
                status,
                request_id,
                message,
            },
            TurnFailure::ResponseTooLarge(limit) => Self::ResponseTooLarge { limit },
            TurnFailure::MalformedResponse(message) => Self::MalformedResponse { message },
            TurnFailure::InvalidResponse(message) => Self::InvalidResponse { message },
            TurnFailure::Cancelled => Self::Cancelled,
        }
    }
}

/// Contains the completed provider output or failure for one invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "payload", rename_all = "snake_case")]
pub enum TurnResult {
    /// Contains a complete accepted provider response.
    Completed {
        /// Identifies the exact invocation that produced the response.
        invocation_id: InvocationId,
        /// Stores the provider-neutral assistant output.
        output: ConversationModelOutput,
    },
    /// Contains a provider or transport failure.
    Failed {
        /// Identifies the exact invocation that failed.
        invocation_id: InvocationId,
        /// Stores a transport-neutral failure description.
        error: TurnFailure,
    },
}

impl TurnResult {
    /// Converts the transportable result back into the local model result.
    pub fn into_model_result(self) -> Result<ConversationModelOutput, ModelError> {
        match self {
            Self::Completed {
                invocation_id: _invocation_id,
                output,
            } => Ok(output),
            Self::Failed {
                invocation_id: _invocation_id,
                error,
            } => Err(error.into()),
        }
    }
}

/// Executes one transport-neutral invocation through a local model adapter.
pub fn execute_local_turn<M: ConversationModel>(
    model: &mut M,
    invocation: &TurnInvocation,
    events: &mut dyn ModelEventSink,
    cancellation: CancellationToken,
) -> TurnResult {
    let invocation_id = invocation.invocation().id().clone();
    match model.generate_blocking(&invocation.invocation().request, events, cancellation) {
        Ok(output) => TurnResult::Completed {
            invocation_id,
            output,
        },
        Err(error) => TurnResult::Failed {
            invocation_id,
            error: error.into(),
        },
    }
}
