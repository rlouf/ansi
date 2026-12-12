//! Only adapters encode the session protocol. The actor can inspect an
//! outcome or rejection without parsing text or indexing a JSON object.
use super::*;
use ansi_session::delegation::SessionSummary;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(in crate::runtime) struct Queued {
    pub(super) turn: usize,
    pub(super) event_id: String,
    pub(super) queue_item_id: String,
    pub(super) run_id: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(in crate::runtime) enum Reply {
    Status(Box<SessionSummary>),
    Sent {
        #[serde(flatten)]
        session: Box<SessionSummary>,
        queued: Queued,
    },
    List {
        sessions: Vec<SessionSummary>,
    },
    Named {
        session: String,
        name: Option<String>,
    },
    Forked {
        session: String,
    },
    Bound {
        session: String,
        workspace: Option<Value>,
    },
    Recorded {
        event_id: String,
        inserted: bool,
    },
}

impl Reply {
    pub(super) fn status(
        dispatch: &Dispatch,
        id: &str,
        child: Option<&crate::runtime_services::Delegation>,
    ) -> Result<Self, RuntimeError> {
        Ok(Self::Status(Box::new(session_summary(
            dispatch, id, child,
        )?)))
    }

    pub(in crate::runtime) fn encode(self) -> Result<Value, RuntimeError> {
        serde_json::to_value(self).map_err(RuntimeError::from)
    }
}

#[derive(Debug)]
pub(in crate::runtime) enum Rejection {
    Unknown(String),
    Ambiguous(String),
    Conflict(&'static str),
    Forbidden(&'static str),
    Stopping,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(id) => write!(f, "unknown session ID {id:?}"),
            Self::Ambiguous(id) => write!(f, "ambiguous session ID {id:?}; use a longer prefix"),
            Self::Conflict(reason) | Self::Forbidden(reason) => f.write_str(reason),
            Self::Stopping => f.write_str("the runtime is stopping"),
        }
    }
}

impl std::error::Error for Rejection {}
