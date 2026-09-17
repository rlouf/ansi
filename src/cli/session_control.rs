//! A typed client for the runtime's sessions, the `sessions/` directory at
//! the root of its namespace.
//!
//! Every request the CLI sends is a [`SessionAction`], so what is written
//! or read is spelled out once, in [`SessionAction::params`] and
//! [`SessionControlClient::call`]: a child is admitted by a line to its
//! parent's `agents/new`, a session shown by reading its `status`, its
//! questions by reading `questions`, and everything else is a line to its
//! `ctl`. Replies stay JSON values because the runtime owns their shape;
//! the accessors at the bottom name the few fields the CLI reads.

use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::{CliError, session_backend_error};
use crate::host::{FollowedTurn, RootClient};

/// The variable that carries an executor lease token into a child process.
pub(super) const LEASE_VARIABLE: &str = "ANSI_EXECUTOR_LEASE";

/// How often a parent retries releasing its wait until the child is ready.
const WAIT_RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// One request to the runtime's child service.
pub(super) enum SessionAction<'a> {
    /// Queues a new child.
    Admit(Admission<'a>),
    /// Lists every child and every failed setup.
    /// Shows one child by id or unique prefix.
    Show { id: &'a str },
    /// Cancels a child and its descendants.
    Cancel { id: &'a str, cascade: bool },
    /// Queues a follow-up in a child's worktree.
    Send { id: &'a str, text: &'a str },
    /// Answers a child's pending question; a terminal answer names the claim
    /// it fulfils, an administrative one does not.
    Answer {
        id: &'a str,
        text: &'a str,
        claim: Option<QuestionClaim<'a>>,
    },
    /// Lists a child's questions.
    Questions { id: &'a str },
    /// Claims a question for this process's terminal.
    ClaimInput {
        id: &'a str,
        claim: QuestionClaim<'a>,
        pid: u32,
    },
    /// Marks the parent as waiting on a child child.
    WaitOn { id: &'a str },
    /// Releases the parent's wait on a child child.
    WaitOff { id: &'a str },
    /// Registers where a shell wants its history import notice written.
    HistoryNotice { id: &'a str, path: &'a Path },
}

/// What a new child needs to start.
pub(super) struct Admission<'a> {
    pub(super) parent: &'a str,
    pub(super) objective: &'a str,
    pub(super) stdin: Option<&'a str>,
    pub(super) cwd: PathBuf,
    pub(super) revision_id: &'a str,
    pub(super) agent: &'a str,
    pub(super) history_notice: Option<&'a Path>,
    pub(super) strict_filter: bool,
}

/// Which question a terminal is answering, and who claimed it.
pub(super) struct QuestionClaim<'a> {
    pub(super) question_id: &'a str,
    pub(super) owner: &'a str,
}

impl SessionAction<'_> {
    fn params(&self) -> Map<String, Value> {
        let value = match self {
            Self::Admit(admission) => json!({
                "action": "admit",
                "key": uuid::Uuid::new_v4().to_string(),
                "parent": admission.parent,
                "objective": admission.objective,
                "stdin": admission.stdin,
                "cwd": admission.cwd,
                "revision_id": admission.revision_id,
                "agent": admission.agent,
                "history_notice": admission.history_notice,
                "strict_filter": admission.strict_filter,
            }),
            Self::Show { id } => json!({"action": "show", "id": id}),
            Self::Cancel { id, cascade } => {
                json!({"action": "cancel", "id": id, "cascade": cascade})
            }
            Self::Send { id, text } => json!({"action": "send", "id": id, "text": text}),
            Self::Answer { id, text, claim } => match claim {
                Some(claim) => json!({
                    "action": "answer",
                    "id": id,
                    "text": text,
                    "question_id": claim.question_id,
                    "owner": claim.owner,
                }),
                None => json!({"action": "answer", "id": id, "text": text}),
            },
            Self::Questions { id } => json!({"action": "questions", "id": id}),
            Self::ClaimInput { id, claim, pid } => json!({
                "action": "claim_input",
                "id": id,
                "question_id": claim.question_id,
                "owner": claim.owner,
                "pid": pid,
            }),
            Self::WaitOn { id } => json!({"action": "wait_on", "id": id}),
            Self::WaitOff { id } => json!({"action": "wait_off", "id": id}),
            Self::HistoryNotice { id, path } => {
                json!({"action": "history_notice", "id": id, "path": path})
            }
        };
        match value {
            Value::Object(map) => map,
            Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_) => Map::new(),
        }
    }

    /// A parent's release of its wait is retried until the runtime confirms
    /// the child is ready to be left alone.
    const fn retries_until_ready(&self) -> bool {
        match self {
            Self::WaitOff { id: _id } => true,
            Self::Admit(_)
            | Self::Show { .. }
            | Self::Send { .. }
            | Self::Cancel { .. }
            | Self::Answer { .. }
            | Self::Questions { .. }
            | Self::ClaimInput { .. }
            | Self::WaitOn { .. }
            | Self::HistoryNotice { .. } => false,
        }
    }
}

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
    pub(super) fn call(&self, action: SessionAction<'_>) -> Result<Value, CliError> {
        let mut params = action.params();
        if let Some(lease) = &self.lease {
            params.insert("lease".to_owned(), Value::String(lease.clone()));
        }
        let op = params
            .remove("action")
            .and_then(|action| action.as_str().map(str::to_owned))
            .unwrap_or_default();
        let id = params
            .remove("id")
            .and_then(|id| id.as_str().map(str::to_owned))
            .unwrap_or_default();
        match op.as_str() {
            "admit" => {
                let parent = params
                    .remove("parent")
                    .and_then(|parent| parent.as_str().map(str::to_owned))
                    .unwrap_or_default();
                let receipt = self
                    .client
                    .call_raw(
                        &format!("sessions/{parent}/agents/new"),
                        &Value::Object(params),
                    )
                    .map_err(session_backend_error)?;
                let child = String::from_utf8_lossy(&receipt)
                    .trim()
                    .trim_start_matches("/agents/")
                    .to_owned();
                self.status(&child)
            }
            "show" => self.status(&id),
            "questions" => Ok(json!({
                "questions": self
                    .client
                    .read(&format!("sessions/{id}/questions"))
                    .map_err(session_backend_error)?
            })),
            _op => {
                params.insert("op".to_owned(), Value::String(op));
                loop {
                    let value = self
                        .client
                        .call(
                            &format!("sessions/{id}/ctl"),
                            &Value::Object(params.clone()),
                        )
                        .map_err(session_backend_error)?;
                    if !action.retries_until_ready() || value["ready"] != false {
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
        self.call(SessionAction::WaitOn { id })?;
        let result = follow();
        let _released = self.call(SessionAction::WaitOff { id });
        result
    }

    /// Cancels the session whose run asked a question this process cannot
    /// answer; the session's active turn is that run.
    pub(super) fn cancel_run(&self, session: &str, _run: &str, _reason: &str) {
        let _cancelled = self.client.call(
            &format!("sessions/{session}/ctl"),
            &json!({"op": "cancel", "cascade": false}),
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
