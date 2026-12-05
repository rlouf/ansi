//! Typed client for the runtime's `sessions/` namespace root directory.
//!
//! Every request is a [`SessionRequest`], and [`SessionControlClient::call`]
//! routes it to the right 9P file: child admission writes to its parent's
//! `sessions/new`, `show` reads `sessions/<id>/status`, and control actions
//! write a JSON line to `sessions/<id>/ctl`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::{FollowedTurn, RootClient, SessionRequest, ensure_runtime};

/// A connection to the session control of the runtime serving one database.
pub struct SessionControlClient {
    client: RootClient,
    socket: PathBuf,
}

impl SessionControlClient {
    /// Connects to the runtime serving `database`, starting one for
    /// `workspace` first when none is running.
    ///
    /// # Errors
    ///
    /// Returns an error when the runtime cannot be started or reached.
    pub fn ensure(workspace: &Path, database: &Path) -> Result<Self, String> {
        let socket = ensure_runtime(workspace, database)?;
        Self::connect(&socket)
    }

    /// Connects to the runtime listening on `socket`.
    ///
    /// # Errors
    ///
    /// Returns an error when the socket does not answer.
    pub fn connect(socket: &Path) -> Result<Self, String> {
        let client = RootClient::attach(socket).map_err(|error| error.to_string())?;
        Ok(Self {
            client,
            socket: socket.to_path_buf(),
        })
    }

    /// Returns the socket this client talks to, for attaching a host to the same runtime.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Returns the underlying root 9P client for callers that also issue
    /// non-session root RPCs (such as `journal/publish`) without opening a
    /// redundant connection.
    #[must_use]
    pub fn root(&self) -> &RootClient {
        &self.client
    }

    /// Sends one session-control request and returns the runtime's JSON reply.
    ///
    /// # Errors
    ///
    /// Returns an error when the runtime rejects the request or the connection fails.
    pub fn call(&self, request: &SessionRequest) -> Result<Value, String> {
        match request {
            SessionRequest::Admit(admission) => {
                let mut params = request.to_params();
                params.remove("action");
                params.remove("parent");
                let receipt = self
                    .client
                    .call_raw(
                        &format!("sessions/{}/sessions/new", admission.parent),
                        &Value::Object(params),
                    )
                    .map_err(|error| error.to_string())?;
                let child = String::from_utf8_lossy(&receipt)
                    .trim()
                    .trim_start_matches("/sessions/")
                    .to_owned();
                self.status(&child)
            }
            SessionRequest::Show { id } => self.status(id),
            SessionRequest::List => {
                let entries = self
                    .client
                    .session_index()
                    .map_err(|error| error.to_string())?;
                let mut sessions = Vec::with_capacity(entries.len());
                for entry in entries {
                    sessions.push(self.status(&entry.id)?);
                }
                Ok(serde_json::json!({ "sessions": sessions }))
            }
            SessionRequest::Cancel { id, .. }
            | SessionRequest::Send(crate::session_request::Message { id, .. })
            | SessionRequest::Name { id, .. }
            | SessionRequest::Fork { id, .. }
            | SessionRequest::Bind { id, .. }
            | SessionRequest::Command { id, .. } => {
                let line = Value::Object(request.to_ctl_line());
                self.client
                    .call(&format!("sessions/{id}/ctl"), &line)
                    .map_err(|error| error.to_string())
            }
        }
    }

    /// Reads one session's status by id, name, or unambiguous prefix.
    fn status(&self, selector: &str) -> Result<Value, String> {
        self.client
            .read(&format!("sessions/{selector}/status"))
            .map_err(|error| error.to_string())
    }
}

/// Parsed fields from a `show` or `admit` reply needed to follow a child session.
pub struct SessionReply {
    /// Child session ID.
    pub id: String,
    /// Child workspace directory.
    pub workspace: PathBuf,
    /// Active turn identifiers needed to follow the child's run.
    pub follow: FollowedTurn,
}

impl SessionReply {
    /// Parses a `show` or `admit` reply from [`SessionControlClient::call`].
    ///
    /// # Errors
    ///
    /// Returns an error when the reply lacks the child's id, workspace, queue item, or run.
    pub fn parse(reply: &Value) -> Result<Self, String> {
        let field = |name: &str, value: &Value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("the runtime's job reply has no {name}"))
        };
        Ok(Self {
            id: field("id", &reply["id"])?,
            workspace: PathBuf::from(field("workspace", &reply["workspace"]["directory"])?),
            follow: FollowedTurn {
                queue_item_id: field("queue item", &reply["queue_item_id"])?,
                run_id: field("run", &reply["run_id"])?,
                objective: reply["objective"].as_str().unwrap_or_default().to_owned(),
            },
        })
    }
}
