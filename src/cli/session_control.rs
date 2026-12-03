//! A typed client for the runtime's sessions, the `sessions/` directory at
//! the root of its namespace.
//!
//! Every request the CLI sends is a [`SessionRequest`], the runtime's own
//! vocabulary, and [`SessionControlClient::call`] says where it goes: a
//! child is admitted by a line to its
//! parent's `agents/new`, a session shown by reading its `status`, its
//! questions by reading `questions`, and everything else is a line to its
//! `ctl`. Replies stay JSON values because the runtime owns their shape;
//! the accessors at the bottom name the few fields the CLI reads.

use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::{CliError, session_backend_error};
use crate::host::{FollowedTurn, RootClient, SessionRequest};

/// The variable that carries an executor lease token into a child process.
pub(super) const LEASE_VARIABLE: &str = "ANSI_EXECUTOR_LEASE";

/// How often a parent retries releasing its wait until the child is ready.
const WAIT_RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// A connection to the session control of the runtime serving one database.
pub(super) struct SessionControlClient {
    client: RootClient,
    socket: PathBuf,
    lease: Option<String>,
}

impl SessionControlClient {
    /// Connects to the runtime serving `database`, starting one for
    /// `workspace` first when none is.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the runtime cannot be started or reached.
    pub(super) fn ensure(workspace: &Path, database: &Path) -> Result<Self, CliError> {
        let socket = super::serve::ensure_runtime(workspace, database)?;
        Self::connect(&socket)
    }

    /// Connects to the runtime listening on `socket`.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the socket does not answer.
    pub(super) fn connect(socket: &Path) -> Result<Self, CliError> {
        let client = RootClient::attach(socket).map_err(session_backend_error)?;
        Ok(Self {
            client,
            socket: socket.to_path_buf(),
            lease: env::var(LEASE_VARIABLE).ok(),
        })
    }

    /// The socket this client talks to, for attaching a host to the same runtime.
    pub(super) fn socket(&self) -> &Path {
        &self.socket
    }

    /// Reports whether this process runs under an executor lease, that is,
    /// as a child of a model's turn rather than at a person's prompt.
    pub(super) fn delegated(&self) -> bool {
        self.lease.is_some()
    }

    /// Sends one request and returns the runtime's reply.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the runtime rejects the request or the
    /// connection fails.
    pub(super) fn call(&self, request: &SessionRequest) -> Result<Value, CliError> {
        let lease = |mut params: Map<String, Value>| {
            if let Some(lease) = &self.lease {
                params.insert("lease".to_owned(), Value::String(lease.clone()));
            }
            Value::Object(params)
        };
        match request {
            SessionRequest::Admit(admission) => {
                let mut params = request.to_params();
                params.remove("action");
                params.remove("parent");
                let receipt = self
                    .client
                    .call_raw(
                        &format!("sessions/{}/sessions/new", admission.parent),
                        &lease(params),
                    )
                    .map_err(session_backend_error)?;
                let child = String::from_utf8_lossy(&receipt)
                    .trim()
                    .trim_start_matches("/sessions/")
                    .to_owned();
                self.status(&child)
            }
            SessionRequest::Show { id } => self.status(id),
            SessionRequest::Questions { id } => Ok(json!({
                "questions": self
                    .client
                    .read(&format!("sessions/{id}/questions"))
                    .map_err(session_backend_error)?
            })),
            _ctl => {
                let id = request.session_id().unwrap_or_default();
                let line = lease(request.to_ctl_line());
                // A parent's release of its wait is retried until the
                // runtime confirms the child is ready to be left alone.
                let retries = matches!(request, SessionRequest::WaitOff { .. });
                loop {
                    let value = self
                        .client
                        .call(&format!("sessions/{id}/ctl"), &line)
                        .map_err(session_backend_error)?;
                    if !retries || value["ready"] != false {
                        return Ok(value);
                    }
                    std::thread::sleep(WAIT_RETRY_INTERVAL);
                }
            }
        }
    }

    /// Reads one session's status by id, name, or unambiguous prefix.
    fn status(&self, selector: &str) -> Result<Value, CliError> {
        self.client
            .read(&format!("sessions/{selector}/status"))
            .map_err(session_backend_error)
    }

    /// Runs `follow` while the parent turn is marked as waiting on `id`,
    /// when this process runs under a lease; otherwise just runs it.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the wait cannot be registered, or the
    /// error `follow` returned.
    pub(super) fn while_waiting_on<T>(
        &self,
        id: &str,
        follow: impl FnOnce() -> Result<T, CliError>,
    ) -> Result<T, CliError> {
        if !self.delegated() {
            return follow();
        }
        self.call(&SessionRequest::WaitOn { id: id.to_owned() })?;
        let result = follow();
        let _released = self.call(&SessionRequest::WaitOff { id: id.to_owned() });
        result
    }

    /// Cancels the run that asked a question this process cannot answer.
    pub(super) fn cancel_run(&self, session: &str, run: &str, reason: &str) {
        let _cancelled = self.client.call(
            &format!("sessions/{session}/ctl"),
            &Value::Object(
                SessionRequest::Cancel {
                    id: session.to_owned(),
                    run: Some(run.to_owned()),
                    reason: Some(reason.to_owned()),
                    cascade: false,
                }
                .to_ctl_line(),
            ),
        );
    }
}

/// What the runtime says about one child, as far as following it needs.
pub(super) struct SessionReply {
    pub(super) id: String,
    pub(super) workspace: PathBuf,
    pub(super) follow: FollowedTurn,
}

impl SessionReply {
    /// Reads a `show` or `admit` reply.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the reply lacks the child's id, workspace,
    /// queue item, or run.
    pub(super) fn parse(reply: &Value) -> Result<Self, CliError> {
        let field = |name: &str, value: &Value| {
            value.as_str().map(str::to_owned).ok_or_else(|| {
                session_backend_error(format!("the runtime's job reply has no {name}"))
            })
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

/// The first question of `questions` still waiting for an answer.
pub(super) fn open_question(questions: &Value) -> Option<&Value> {
    let questions = questions["questions"].as_array()?;
    let mut open = None;
    for question in questions {
        if question["answer"].is_null() && question["closed"] != true {
            open = Some(question);
            break;
        }
    }
    open
}
