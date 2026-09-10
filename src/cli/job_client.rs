//! A typed client for the runtime's `ansi.jobs` method.
//!
//! Every request the CLI sends is a [`JobAction`], so the wire format is
//! spelled out once, in [`JobAction::params`]. Replies stay JSON values
//! because the runtime owns their shape; the accessors at the bottom name
//! the few fields the CLI reads.

use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::{CliError, session_backend_error};
use crate::host::{IpcClient, JobRef};

/// The variable that carries an executor lease token into a child process.
pub(super) const LEASE_VARIABLE: &str = "ANSI_EXECUTOR_LEASE";

/// How often a parent retries releasing its wait until the child is ready.
const WAIT_RETRY_INTERVAL: Duration = Duration::from_millis(25);

/// One request to the runtime's job service.
pub(super) enum JobAction<'a> {
    /// Queues a new job.
    Admit(Admission<'a>),
    /// Lists every job and every failed setup.
    List,
    /// Shows one job by id or unique prefix.
    Show { id: &'a str },
    /// Cancels a job and its descendants.
    Cancel { id: &'a str },
    /// Queues a follow-up in a job's worktree.
    Send { id: &'a str, text: &'a str },
    /// Answers a job's pending question; a terminal answer names the claim
    /// it fulfils, an administrative one does not.
    Answer {
        id: &'a str,
        text: &'a str,
        claim: Option<QuestionClaim<'a>>,
    },
    /// Asks the supervising human or agent a question.
    Ask { text: &'a str },
    /// Lists a job's questions.
    Questions { id: &'a str },
    /// Shows one question and its answer once ready.
    QuestionShow { question_id: &'a str },
    /// Claims a question for this process's terminal.
    ClaimInput {
        id: &'a str,
        claim: QuestionClaim<'a>,
        pid: u32,
    },
    /// Marks the parent as waiting on a child job.
    WaitOn { id: &'a str },
    /// Releases the parent's wait on a child job.
    WaitOff { id: &'a str },
    /// Registers where a shell wants its history import notice written.
    HistoryNotice { id: &'a str, path: &'a Path },
    /// Fetches the commands the runtime wants a shell to run.
    ExecutionRequests { id: &'a str },
    /// Reports that the shell staged a command.
    ExecutionAccepted { id: &'a str, request: &'a str },
    /// Reports that the person started the staged command.
    ExecutionStarted { id: &'a str, request: &'a str },
    /// Withdraws a staged command that will not run.
    ExecutionCancel { id: &'a str, request: &'a str },
    /// Returns a command's result.
    ExecutionResult {
        id: &'a str,
        request: &'a str,
        cwd: &'a str,
        error: Option<&'a str>,
        output: ExecutionOutput<'a>,
    },
}

/// What a new job needs to start.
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

/// What a shell command left behind.
pub(super) struct ExecutionOutput<'a> {
    pub(super) status: i64,
    pub(super) stdout: &'a str,
    pub(super) stderr: &'a str,
    pub(super) duration_ms: u64,
}

impl JobAction<'_> {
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
            Self::List => json!({"action": "list"}),
            Self::Show { id } => json!({"action": "show", "id": id}),
            Self::Cancel { id } => json!({"action": "cancel", "id": id}),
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
            Self::Ask { text } => json!({"action": "ask", "text": text}),
            Self::Questions { id } => json!({"action": "questions", "id": id}),
            Self::QuestionShow { question_id } => {
                json!({"action": "question_show", "question_id": question_id})
            }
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
            Self::ExecutionRequests { id } => json!({"action": "execution_requests", "id": id}),
            Self::ExecutionAccepted { id, request } => {
                json!({"action": "execution_accepted", "id": id, "request": request})
            }
            Self::ExecutionStarted { id, request } => {
                json!({"action": "execution_started", "id": id, "request": request})
            }
            Self::ExecutionCancel { id, request } => {
                json!({"action": "execution_cancel", "id": id, "request": request})
            }
            Self::ExecutionResult {
                id,
                request,
                cwd,
                error,
                output,
            } => json!({
                "action": "execution_result",
                "id": id,
                "request": request,
                "cwd": cwd,
                "error": error,
                "output": {
                    "status": output.status,
                    "stdout": output.stdout,
                    "stderr": output.stderr,
                    "timed_out": false,
                    "duration_ms": output.duration_ms,
                },
            }),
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
            | Self::List
            | Self::Show { .. }
            | Self::Cancel { .. }
            | Self::Send { .. }
            | Self::Answer { .. }
            | Self::Ask { .. }
            | Self::Questions { .. }
            | Self::QuestionShow { .. }
            | Self::ClaimInput { .. }
            | Self::WaitOn { .. }
            | Self::HistoryNotice { .. }
            | Self::ExecutionRequests { .. }
            | Self::ExecutionAccepted { .. }
            | Self::ExecutionStarted { .. }
            | Self::ExecutionCancel { .. }
            | Self::ExecutionResult { .. } => false,
        }
    }
}

/// A connection to the job service of the runtime serving one database.
pub(super) struct JobClient {
    client: IpcClient,
    socket: PathBuf,
    lease: Option<String>,
}

impl JobClient {
    /// Connects to the runtime serving `database`, starting one for
    /// `workspace` first when none is.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the runtime cannot be started or reached.
    pub(super) fn ensure(workspace: &Path, database: &Path) -> Result<Self, CliError> {
        let socket = super::serve::ensure_job_runtime(workspace, database)?;
        Self::connect(&socket)
    }

    /// Connects to the runtime listening on `socket`.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the socket does not answer.
    pub(super) fn connect(socket: &Path) -> Result<Self, CliError> {
        let client = IpcClient::connect(socket).map_err(session_backend_error)?;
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
    pub(super) fn call(&self, action: JobAction<'_>) -> Result<Value, CliError> {
        let mut params = action.params();
        if let Some(lease) = &self.lease {
            params.insert("lease".to_owned(), Value::String(lease.clone()));
        }
        loop {
            let value = self
                .client
                .request("ansi.jobs", params.clone())
                .map_err(session_backend_error)?;
            if !action.retries_until_ready() || value["ready"] != false {
                return Ok(value);
            }
            std::thread::sleep(WAIT_RETRY_INTERVAL);
        }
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
        self.call(JobAction::WaitOn { id })?;
        let result = follow();
        let _released = self.call(JobAction::WaitOff { id });
        result
    }

    /// Cancels the run that asked a question this process cannot answer.
    pub(super) fn cancel_run(&self, session: &str, run: &str, reason: &str) {
        let params = json!({"session_id": session, "run_id": run, "reason": reason});
        let Value::Object(params) = params else {
            return;
        };
        let _cancelled = self.client.request("session.cancel", params);
    }
}

/// What the runtime says about one job, as far as following it needs.
pub(super) struct JobReply {
    pub(super) id: String,
    pub(super) workspace: PathBuf,
    pub(super) follow: JobRef,
}

impl JobReply {
    /// Reads a `show` or `admit` reply.
    ///
    /// # Errors
    ///
    /// Returns [`CliError`] when the reply lacks the job's id, workspace,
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
            follow: JobRef {
                queue_item_id: field("queue item", &reply["queue_item_id"])?,
                run_id: field("run", &reply["run_id"])?,
                objective: reply["objective"].as_str().unwrap_or_default().to_owned(),
            },
        })
    }
}

/// The stable id of a job in a listing.
pub(super) fn job_id(job: &Value) -> Option<&str> {
    job["id"].as_str()
}

/// The worktree of a job in a listing.
pub(super) fn job_workspace(job: &Value) -> Option<&Path> {
    job["workspace"]["directory"].as_str().map(Path::new)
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
