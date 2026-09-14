use crate::shell::{MAX_OUTPUT_BYTES, PersistentShell, ShellOutput};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{
        AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter,
    },
    process::Command,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

const DEFAULT_TIMEOUT_MS: u64 = 300_000;
const MAX_TIMEOUT_MS: u64 = 900_000;
const SESSION_START_TIMEOUT: Duration = Duration::from_secs(10);
const IDENTIFIER_MAX_BYTES: usize = 64;
const PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Copy)]
struct ProtocolLimits {
    max_sessions: usize,
    session_queue_capacity: usize,
    response_queue_capacity: usize,
    max_line_bytes: usize,
}

impl Default for ProtocolLimits {
    fn default() -> Self {
        Self {
            max_sessions: 16,
            session_queue_capacity: 4,
            response_queue_capacity: 16,
            max_line_bytes: 256 * 1024,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum CommandRequest {
    Hello {
        version: u32,
    },
    Open {
        id: String,
        session: String,
        actor: String,
        workspace: String,
    },
    Exec {
        id: String,
        session: String,
        command: String,
        timeout_ms: Option<u64>,
        #[serde(default)]
        generation: u64,
    },
    Terminal {
        id: String,
        session: String,
        action: String,
        #[serde(default)]
        data: Vec<u8>,
        rows: u16,
        columns: u16,
        #[serde(default)]
        generation: u64,
    },
    Close {
        id: String,
        session: String,
    },
    Abort {
        id: String,
        session: String,
    },
    Shutdown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResponseKind {
    Ready,
    Opened,
    Result,
    Closed,
    Aborted,
    Error,
    ShutdownComplete,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ErrorCode {
    InvalidRequest,
    UnsupportedVersion,
    SessionNotOpen,
    SessionAlreadyOpen,
    SessionClosing,
    ActorUnavailable,
    WorkspaceUnavailable,
    WorkspaceInUse,
    CapacityExceeded,
    SandboxStartFailed,
    Internal,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct WireLimits {
    max_sessions: usize,
    max_queued_commands_per_session: usize,
    max_request_bytes: usize,
    max_output_bytes: usize,
    default_timeout_ms: u64,
    max_timeout_ms: u64,
}

impl WireLimits {
    fn from_protocol(limits: ProtocolLimits) -> Self {
        Self {
            max_sessions: limits.max_sessions,
            max_queued_commands_per_session: limits.session_queue_capacity,
            max_request_bytes: limits.max_line_bytes,
            max_output_bytes: MAX_OUTPUT_BYTES,
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            max_timeout_ms: MAX_TIMEOUT_MS,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Deserialize, Serialize)]
struct CommandResponse {
    #[serde(rename = "type")]
    kind: ResponseKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "is_false")]
    terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limits: Option<WireLimits>,
}

impl CommandResponse {
    fn ready(limits: ProtocolLimits) -> Self {
        Self {
            kind: ResponseKind::Ready,
            id: None,
            session: None,
            exit_code: None,
            output: String::new(),
            error: None,
            code: None,
            terminal: false,
            version: Some(PROTOCOL_VERSION),
            limits: Some(WireLimits::from_protocol(limits)),
        }
    }

    fn shutdown_complete() -> Self {
        Self {
            kind: ResponseKind::ShutdownComplete,
            id: None,
            session: None,
            exit_code: None,
            output: String::new(),
            error: None,
            code: None,
            terminal: false,
            version: None,
            limits: None,
        }
    }

    fn success(kind: ResponseKind, id: String, session: &SessionId) -> Self {
        Self {
            kind,
            id: Some(id),
            session: Some(session.0.clone()),
            exit_code: None,
            output: String::new(),
            error: None,
            code: None,
            terminal: false,
            version: None,
            limits: None,
        }
    }

    fn execution(id: String, session: &SessionId, output: ShellOutput) -> Self {
        let ShellOutput { exit_code, output } = output;
        Self {
            kind: ResponseKind::Result,
            id: Some(id),
            session: Some(session.0.clone()),
            exit_code: Some(exit_code),
            output: String::from_utf8_lossy(&output).into_owned(),
            error: None,
            code: None,
            terminal: false,
            version: None,
            limits: None,
        }
    }

    fn request_error(
        id: Option<String>,
        session: Option<String>,
        code: ErrorCode,
        error: impl Into<String>,
    ) -> Self {
        Self {
            kind: ResponseKind::Error,
            id,
            session,
            exit_code: None,
            output: String::new(),
            error: Some(error.into()),
            code: Some(code),
            terminal: false,
            version: None,
            limits: None,
        }
    }

    fn execution_error(id: String, session: &SessionId, error: impl Into<String>) -> Self {
        Self {
            kind: ResponseKind::Result,
            id: Some(id),
            session: Some(session.0.clone()),
            exit_code: None,
            output: String::new(),
            error: Some(error.into()),
            code: None,
            terminal: true,
            version: None,
            limits: None,
        }
    }
}

fn parse_request(line: &str) -> Result<CommandRequest, String> {
    serde_json::from_str(line).map_err(|error| format!("invalid request: {error}"))
}

fn validate_identifier(value: &str, description: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{description} cannot be empty"));
    }
    if value.len() > IDENTIFIER_MAX_BYTES {
        return Err(format!(
            "{description} cannot exceed {IDENTIFIER_MAX_BYTES} bytes"
        ));
    }
    for byte in value.bytes() {
        let valid = byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_';
        if !valid {
            return Err(format!(
                "{description} can contain only ASCII letters, digits, '-' and '_'"
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct SessionId(String);

impl SessionId {
    fn parse(value: &str) -> Result<Self, String> {
        validate_identifier(value, "session")?;
        Ok(Self(value.to_string()))
    }
}

#[derive(Debug)]
struct ActorId(String);

impl ActorId {
    fn parse(value: &str) -> Result<Self, String> {
        validate_identifier(value, "actor")?;
        Ok(Self(value.to_string()))
    }
}

#[derive(Debug)]
struct WorkspaceName(String);

impl WorkspaceName {
    fn parse(value: &str) -> Result<Self, String> {
        if value.is_empty() || value.len() > 4096 {
            return Err("workspace must contain 1–4096 bytes".into());
        }
        for component in value.split('/') {
            if component.is_empty()
                || component == "."
                || component == ".."
                || component.contains('\0')
            {
                return Err(
                    "workspace must be a relative path without empty, dot or parent components"
                        .into(),
                );
            }
        }
        Ok(Self(value.to_string()))
    }
}

fn select_workspace(root: &Path, workspace: &WorkspaceName) -> Result<PathBuf, String> {
    let WorkspaceName(workspace) = workspace;
    let workspace = root.join(workspace);
    let metadata = std::fs::symlink_metadata(&workspace)
        .map_err(|error| format!("workspace {} is unavailable: {error}", workspace.display()))?;
    if metadata.file_type().is_symlink() {
        return Err("workspace must not be a symbolic link".to_string());
    }
    if !metadata.is_dir() {
        return Err("workspace must be a directory".to_string());
    }
    let workspace = workspace
        .canonicalize()
        .map_err(|error| format!("workspace could not be resolved: {error}"))?;
    if workspace == root || !workspace.starts_with(root) {
        return Err("workspace must remain beneath the workspace root".to_string());
    }
    Ok(workspace)
}

fn select_actor(root: &Path, actor: &ActorId) -> Result<PathBuf, String> {
    let ActorId(actor) = actor;
    let actor = root.join(actor);
    let metadata = std::fs::symlink_metadata(&actor)
        .map_err(|error| format!("actor {} is unavailable: {error}", actor.display()))?;
    if metadata.file_type().is_symlink() {
        return Err("actor must not be a symbolic link".to_string());
    }
    if !metadata.is_dir() {
        return Err("actor must be a directory".to_string());
    }
    let actor = actor
        .canonicalize()
        .map_err(|error| format!("actor could not be resolved: {error}"))?;
    if actor.parent() != Some(root) {
        return Err("actor must be a direct child of the actor root".to_string());
    }
    for required in ["help", "self"] {
        let path = actor.join(required);
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            format!(
                "actor {} has no regular {required} file: {error}",
                actor.display()
            )
        })?;
        if !metadata.is_file() {
            return Err(format!(
                "actor {} has no regular {required} file",
                actor.display()
            ));
        }
    }
    let skills = actor.join("skills");
    let metadata = std::fs::symlink_metadata(&skills)
        .map_err(|error| format!("actor {} has no skills directory: {error}", actor.display()))?;
    if metadata.file_type().is_symlink() {
        return Err("actor skills must not be a symbolic link".to_string());
    }
    if !metadata.is_dir() {
        return Err("actor skills must be a directory".to_string());
    }
    let help = skills.join("help");
    let metadata = std::fs::symlink_metadata(&help).map_err(|error| {
        format!(
            "actor {} has no regular skills/help file: {error}",
            actor.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "actor {} has no regular skills/help file",
            actor.display()
        ));
    }
    Ok(actor)
}

fn request_timeout(timeout_ms: Option<u64>) -> Result<Duration, String> {
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms == 0 {
        return Err("timeout_ms must be greater than zero".to_string());
    }
    if timeout_ms > MAX_TIMEOUT_MS {
        return Err(format!("timeout_ms cannot exceed {MAX_TIMEOUT_MS}"));
    }
    Ok(Duration::from_millis(timeout_ms))
}

async fn write_response<W>(output: &mut W, response: &CommandResponse) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let response = serde_json::to_vec(response).map_err(io::Error::other)?;
    output.write_all(&response).await?;
    output.write_all(b"\n").await?;
    output.flush().await
}

async fn write_responses<W>(
    output: W,
    mut responses: mpsc::Receiver<CommandResponse>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut output = BufWriter::new(output);
    while let Some(response) = responses.recv().await {
        write_response(&mut output, &response).await?;
    }
    Ok(())
}

enum SessionRequest {
    Execute {
        id: String,
        command: String,
        deadline: Duration,
        generation: u64,
    },
    Terminal {
        id: String,
        action: String,
        data: Vec<u8>,
        rows: u16,
        columns: u16,
        generation: u64,
    },
    Close {
        id: Option<String>,
    },
}

enum SessionState {
    Active,
    Closing,
    Aborting { id: String },
}

struct SessionEntry {
    workspace: PathBuf,
    requests: mpsc::Sender<SessionRequest>,
    abort: Option<oneshot::Sender<()>>,
    task: JoinHandle<io::Result<()>>,
    state: SessionState,
}

struct Sessions {
    entries: HashMap<SessionId, SessionEntry>,
    completion_sender: mpsc::UnboundedSender<SessionId>,
    completions: mpsc::UnboundedReceiver<SessionId>,
}

impl Sessions {
    fn new() -> Self {
        let (completion_sender, completions) = mpsc::unbounded_channel();
        Self {
            entries: HashMap::new(),
            completion_sender,
            completions,
        }
    }
}

async fn send_response(
    responses: &mpsc::Sender<CommandResponse>,
    response: CommandResponse,
) -> io::Result<()> {
    responses
        .send(response)
        .await
        .map_err(|_error| io::Error::new(io::ErrorKind::BrokenPipe, "response writer closed"))
}

#[derive(Clone, Copy)]
enum AbortAvailability {
    Available,
    Unavailable,
}

enum WorkerEvent {
    Abort,
    Request(Option<SessionRequest>),
}

enum ExecutionEnd {
    Aborted,
    Completed(io::Result<ShellOutput>),
}

enum SessionEnd {
    Abort(Vec<String>),
    Close(Option<String>),
    InputClosed,
}

async fn next_worker_event(
    requests: &mut mpsc::Receiver<SessionRequest>,
    abort: &mut oneshot::Receiver<()>,
    abort_availability: &mut AbortAvailability,
) -> WorkerEvent {
    loop {
        match abort_availability {
            AbortAvailability::Available => {
                tokio::select! {
                    biased;
                    result = &mut *abort => {
                        match result {
                            Ok(()) => return WorkerEvent::Abort,
                            Err(_error) => {
                                *abort_availability = AbortAvailability::Unavailable;
                            }
                        }
                    }
                    request = requests.recv() => return WorkerEvent::Request(request),
                }
            }
            AbortAvailability::Unavailable => {
                return WorkerEvent::Request(requests.recv().await);
            }
        }
    }
}

async fn execute_or_abort(
    shell: &mut PersistentShell,
    command: &str,
    deadline: Duration,
    abort: &mut oneshot::Receiver<()>,
    abort_availability: &mut AbortAvailability,
) -> ExecutionEnd {
    let execution = shell.execute(command, deadline);
    tokio::pin!(execution);
    loop {
        match abort_availability {
            AbortAvailability::Available => {
                tokio::select! {
                    biased;
                    result = &mut *abort => {
                        match result {
                            Ok(()) => return ExecutionEnd::Aborted,
                            Err(_error) => {
                                *abort_availability = AbortAvailability::Unavailable;
                            }
                        }
                    }
                    result = &mut execution => return ExecutionEnd::Completed(result),
                }
            }
            AbortAvailability::Unavailable => {
                return ExecutionEnd::Completed(execution.as_mut().await);
            }
        }
    }
}

async fn run_session(
    session: SessionId,
    mut shell: PersistentShell,
    mut requests: mpsc::Receiver<SessionRequest>,
    mut abort: oneshot::Receiver<()>,
    responses: mpsc::Sender<CommandResponse>,
) -> io::Result<()> {
    let mut terminal_error: Option<String> = None;
    let mut current_generation = 0;
    let mut attached = false;
    let mut operation = Ok(());
    let mut abort_availability = AbortAvailability::Available;
    let end = loop {
        let event = next_worker_event(&mut requests, &mut abort, &mut abort_availability).await;
        let request = match event {
            WorkerEvent::Abort => break SessionEnd::Abort(Vec::new()),
            WorkerEvent::Request(Some(request)) => request,
            WorkerEvent::Request(None) => break SessionEnd::InputClosed,
        };
        match request {
            SessionRequest::Execute {
                id,
                command,
                deadline,
                generation,
            } => {
                if generation < current_generation || attached {
                    send_response(
                        &responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::InvalidRequest,
                            "stale shell ownership generation",
                        ),
                    )
                    .await?;
                    continue;
                }
                current_generation = generation;
                let response = match &terminal_error {
                    Some(error) => CommandResponse::execution_error(id, &session, error.clone()),
                    None => {
                        let execution = execute_or_abort(
                            &mut shell,
                            &command,
                            deadline,
                            &mut abort,
                            &mut abort_availability,
                        )
                        .await;
                        match execution {
                            ExecutionEnd::Aborted => break SessionEnd::Abort(vec![id]),
                            ExecutionEnd::Completed(Ok(output)) => {
                                CommandResponse::execution(id, &session, output)
                            }
                            ExecutionEnd::Completed(Err(error)) => {
                                let error = error.to_string();
                                terminal_error = Some(error.clone());
                                CommandResponse::execution_error(id, &session, error)
                            }
                        }
                    }
                };
                if let Err(error) = send_response(&responses, response).await {
                    operation = Err(error);
                    break SessionEnd::InputClosed;
                }
            }
            SessionRequest::Terminal {
                id,
                action,
                data,
                rows,
                columns,
                generation,
            } => {
                if generation < current_generation {
                    send_response(
                        &responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::InvalidRequest,
                            "stale shell ownership generation",
                        ),
                    )
                    .await?;
                    continue;
                }
                current_generation = generation;
                let response = match shell.terminal(&action, &data, rows, columns).await {
                    Ok(output) => {
                        if action == "attach" {
                            attached = true;
                        }
                        if action == "detach" && output.exit_code == 0 {
                            attached = false;
                        }
                        CommandResponse::execution(id, &session, output)
                    }
                    Err(error) => CommandResponse::execution_error(id, &session, error.to_string()),
                };
                send_response(&responses, response).await?;
            }
            SessionRequest::Close { id } => {
                break SessionEnd::Close(id);
            }
        }
    };
    let end = match end {
        SessionEnd::Abort(mut ids) => {
            requests.close();
            while let Some(request) = requests.recv().await {
                match request {
                    SessionRequest::Execute {
                        id,
                        command: _,
                        deadline: _,
                        generation: _,
                    } => ids.push(id),
                    SessionRequest::Terminal {
                        id,
                        action: _,
                        data: _,
                        rows: _,
                        columns: _,
                        generation: _,
                    } => ids.push(id),
                    SessionRequest::Close { id: _ } => {
                        if operation.is_ok() {
                            operation = Err(io::Error::other(
                                "abort found a graceful close in the session queue",
                            ));
                        }
                    }
                }
            }
            SessionEnd::Abort(ids)
        }
        SessionEnd::Close(id) => SessionEnd::Close(id),
        SessionEnd::InputClosed => SessionEnd::InputClosed,
    };
    let cleanup = shell.shutdown().await;
    let SessionEnd::Abort(ids) = end else {
        let SessionEnd::Close(close_id) = end else {
            return combine(operation, cleanup);
        };
        let Some(id) = close_id else {
            return combine(operation, cleanup);
        };
        let response = match cleanup {
            Ok(()) => CommandResponse::success(ResponseKind::Closed, id, &session),
            Err(error) => CommandResponse::request_error(
                Some(id),
                Some(session.0.clone()),
                ErrorCode::Internal,
                format!("session cleanup failed: {error}"),
            ),
        };
        let acknowledgement = send_response(&responses, response).await;
        return combine(operation, acknowledgement);
    };
    for id in ids {
        let response = CommandResponse::execution_error(id, &session, "session aborted");
        if let Err(error) = send_response(&responses, response).await {
            operation = Err(error);
            break;
        }
    }
    combine(operation, cleanup)
}

enum InputLine {
    Text(String),
    Invalid(String),
}

enum Negotiation {
    Accepted,
    Rejected,
}

enum ProtocolEnd {
    InputClosed,
    ProtocolError,
    Shutdown,
}

async fn next_line<R>(input: &mut R, max_bytes: usize) -> io::Result<Option<InputLine>>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let available = input.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() && !oversized {
                return Ok(None);
            }
            break;
        }
        let mut newline = None;
        for (index, byte) in available.iter().enumerate() {
            if *byte == b'\n' {
                newline = Some(index);
                break;
            }
        }
        let content_bytes = match newline {
            Some(index) => index,
            None => available.len(),
        };
        if !oversized {
            let length = line.len().saturating_add(content_bytes);
            if length > max_bytes {
                line.clear();
                oversized = true;
            } else {
                line.extend_from_slice(&available[..content_bytes]);
            }
        }
        let consumed = match newline {
            Some(index) => index + 1,
            None => content_bytes,
        };
        input.consume(consumed);
        if newline.is_some() {
            break;
        }
    }
    if oversized {
        return Ok(Some(InputLine::Invalid(format!(
            "request line exceeds {max_bytes} bytes"
        ))));
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    match String::from_utf8(line) {
        Ok(line) => Ok(Some(InputLine::Text(line))),
        Err(error) => Ok(Some(InputLine::Invalid(format!(
            "request is not UTF-8: {error}"
        )))),
    }
}

async fn negotiate<R>(
    input: &mut R,
    limits: ProtocolLimits,
    responses: &mpsc::Sender<CommandResponse>,
) -> io::Result<Negotiation>
where
    R: AsyncBufRead + Unpin,
{
    let line = match next_line(input, limits.max_line_bytes).await? {
        Some(line) => line,
        None => {
            send_response(
                responses,
                CommandResponse::request_error(
                    None,
                    None,
                    ErrorCode::InvalidRequest,
                    "hello must be the first request",
                ),
            )
            .await?;
            return Ok(Negotiation::Rejected);
        }
    };
    let line = match line {
        InputLine::Text(line) => line,
        InputLine::Invalid(error) => {
            send_response(
                responses,
                CommandResponse::request_error(None, None, ErrorCode::InvalidRequest, error),
            )
            .await?;
            return Ok(Negotiation::Rejected);
        }
    };
    let request = match serde_json::from_str::<CommandRequest>(&line) {
        Ok(request) => request,
        Err(error) => {
            send_response(
                responses,
                CommandResponse::request_error(
                    None,
                    None,
                    ErrorCode::InvalidRequest,
                    format!("invalid hello request: {error}"),
                ),
            )
            .await?;
            return Ok(Negotiation::Rejected);
        }
    };
    match request {
        CommandRequest::Hello { version } if version == PROTOCOL_VERSION => {
            send_response(responses, CommandResponse::ready(limits)).await?;
            Ok(Negotiation::Accepted)
        }
        CommandRequest::Hello { version } => {
            send_response(
                responses,
                CommandResponse::request_error(
                    None,
                    None,
                    ErrorCode::UnsupportedVersion,
                    format!("unsupported protocol version {version}"),
                ),
            )
            .await?;
            Ok(Negotiation::Rejected)
        }
        CommandRequest::Open {
            id: _,
            session: _,
            actor: _,
            workspace: _,
        }
        | CommandRequest::Exec {
            id: _,
            session: _,
            command: _,
            timeout_ms: _,
            generation: _,
        }
        | CommandRequest::Terminal {
            id: _,
            session: _,
            action: _,
            data: _,
            rows: _,
            columns: _,
            generation: _,
        }
        | CommandRequest::Close { id: _, session: _ }
        | CommandRequest::Abort { id: _, session: _ }
        | CommandRequest::Shutdown => {
            send_response(
                responses,
                CommandResponse::request_error(
                    None,
                    None,
                    ErrorCode::InvalidRequest,
                    "hello must be the first request",
                ),
            )
            .await?;
            Ok(Negotiation::Rejected)
        }
    }
}

async fn finish_session(
    session: SessionId,
    entry: SessionEntry,
    responses: &mpsc::Sender<CommandResponse>,
) -> io::Result<()> {
    let SessionEntry {
        workspace: _,
        requests: _,
        abort: _,
        task,
        state,
    } = entry;
    let result = match task.await {
        Ok(result) => result,
        Err(error) => Err(io::Error::other(error)),
    };
    let SessionState::Aborting { id } = state else {
        return result;
    };
    let error = match result.as_ref() {
        Ok(()) => None,
        Err(error) => Some(format!("session abort failed: {error}")),
    };
    let response = match error {
        None => CommandResponse::success(ResponseKind::Aborted, id, &session),
        Some(error) => CommandResponse::request_error(
            Some(id),
            Some(session.0.clone()),
            ErrorCode::Internal,
            error,
        ),
    };
    let acknowledgement = send_response(responses, response).await;
    combine(result, acknowledgement)
}

async fn reap_session(
    sessions: &mut HashMap<SessionId, SessionEntry>,
    session: &SessionId,
    responses: &mpsc::Sender<CommandResponse>,
) -> io::Result<()> {
    let Some(entry) = sessions.remove(session) else {
        return Err(io::Error::other("completed session was not registered"));
    };
    finish_session(session.clone(), entry, responses).await
}

async fn stop_sessions(
    sessions: &mut HashMap<SessionId, SessionEntry>,
    responses: &mpsc::Sender<CommandResponse>,
) -> io::Result<()> {
    let mut entries = Vec::new();
    let mut first_error = None;
    for (session, entry) in sessions.drain() {
        let SessionEntry {
            workspace: _,
            requests,
            abort: _,
            task: _,
            state,
        } = &entry;
        match state {
            SessionState::Active => {
                let result = requests.try_send(SessionRequest::Close { id: None });
                if let Err(error) = result
                    && first_error.is_none()
                {
                    first_error = Some(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("session worker rejected shutdown: {error}"),
                    ));
                }
            }
            SessionState::Closing => {}
            SessionState::Aborting { id: _ } => {}
        }
        entries.push((session, entry));
    }
    for (session, entry) in entries {
        let result = finish_session(session, entry, responses).await;
        match result {
            Ok(()) => {}
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_error) => {}
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn workspace_in_use(sessions: &HashMap<SessionId, SessionEntry>, workspace: &Path) -> bool {
    for SessionEntry {
        workspace: active,
        requests: _,
        abort: _,
        task: _,
        state: _,
    } in sessions.values()
    {
        if active == workspace {
            return true;
        }
    }
    false
}

async fn run_requests<R, F>(
    input: &mut R,
    workspace_root: &Path,
    actor_root: &Path,
    command_factory: &F,
    limits: ProtocolLimits,
    responses: &mpsc::Sender<CommandResponse>,
    sessions: &mut Sessions,
) -> io::Result<ProtocolEnd>
where
    R: AsyncBufRead + Unpin,
    F: Fn(&Path, &Path) -> io::Result<Command>,
{
    loop {
        enum Event {
            Input(io::Result<Option<InputLine>>),
            Completed(Option<SessionId>),
        }

        let event = if sessions.entries.is_empty() {
            Event::Input(next_line(input, limits.max_line_bytes).await)
        } else {
            tokio::select! {
                biased;
                session = sessions.completions.recv() => Event::Completed(session),
                line = next_line(input, limits.max_line_bytes) => Event::Input(line),
            }
        };
        let line = match event {
            Event::Input(Ok(Some(line))) => line,
            Event::Input(Ok(None)) => return Ok(ProtocolEnd::InputClosed),
            Event::Input(Err(error)) => return Err(error),
            Event::Completed(Some(session)) => {
                reap_session(&mut sessions.entries, &session, responses).await?;
                continue;
            }
            Event::Completed(None) => {
                return Err(io::Error::other("session completion channel closed"));
            }
        };
        let line = match line {
            InputLine::Text(line) => line,
            InputLine::Invalid(error) => {
                send_response(
                    responses,
                    CommandResponse::request_error(None, None, ErrorCode::InvalidRequest, error),
                )
                .await?;
                continue;
            }
        };
        let request = match parse_request(&line) {
            Ok(request) => request,
            Err(error) => {
                send_response(
                    responses,
                    CommandResponse::request_error(None, None, ErrorCode::InvalidRequest, error),
                )
                .await?;
                continue;
            }
        };
        match request {
            CommandRequest::Hello { version: _ } => {
                send_response(
                    responses,
                    CommandResponse::request_error(
                        None,
                        None,
                        ErrorCode::InvalidRequest,
                        "hello can be sent only once",
                    ),
                )
                .await?;
                return Ok(ProtocolEnd::ProtocolError);
            }
            CommandRequest::Open {
                id,
                session,
                actor,
                workspace,
            } => {
                let session = match SessionId::parse(&session) {
                    Ok(session) => session,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session),
                                ErrorCode::InvalidRequest,
                                error,
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                let actor = match ActorId::parse(&actor) {
                    Ok(actor) => actor,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::InvalidRequest,
                                error,
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                let workspace = match WorkspaceName::parse(&workspace) {
                    Ok(workspace) => workspace,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::InvalidRequest,
                                error,
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                if sessions.entries.contains_key(&session) {
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::SessionAlreadyOpen,
                            "session is already open",
                        ),
                    )
                    .await?;
                    continue;
                }
                let workspace = match select_workspace(workspace_root, &workspace) {
                    Ok(workspace) => workspace,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::WorkspaceUnavailable,
                                error,
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                if workspace_in_use(&sessions.entries, &workspace) {
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::WorkspaceInUse,
                            "workspace is already in use",
                        ),
                    )
                    .await?;
                    continue;
                }
                let actor = match select_actor(actor_root, &actor) {
                    Ok(actor) => actor,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::ActorUnavailable,
                                error,
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                if sessions.entries.len() >= limits.max_sessions {
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::CapacityExceeded,
                            "maximum open sessions reached",
                        ),
                    )
                    .await?;
                    continue;
                }
                let command = match command_factory(&workspace, &actor) {
                    Ok(command) => command,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::SandboxStartFailed,
                                error.to_string(),
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                let mut shell = match PersistentShell::spawn(command).await {
                    Ok(shell) => shell,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::SandboxStartFailed,
                                error.to_string(),
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                if let Err(error) = shell.execute(":", SESSION_START_TIMEOUT).await {
                    let _shutdown = shell.shutdown().await;
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::SandboxStartFailed,
                            format!("sandbox failed to start: {error}"),
                        ),
                    )
                    .await?;
                    continue;
                }
                let channel_capacity = limits.session_queue_capacity + 1;
                let (requests, request_receiver) = mpsc::channel(channel_capacity);
                let (abort, abort_receiver) = oneshot::channel();
                let worker_session = session.clone();
                let worker_responses = responses.clone();
                let completed_session = session.clone();
                let worker_completion = sessions.completion_sender.clone();
                let task = tokio::spawn(async move {
                    let result = run_session(
                        worker_session,
                        shell,
                        request_receiver,
                        abort_receiver,
                        worker_responses,
                    )
                    .await;
                    let _result = worker_completion.send(completed_session);
                    result
                });
                sessions.entries.insert(
                    session.clone(),
                    SessionEntry {
                        workspace,
                        requests,
                        abort: Some(abort),
                        task,
                        state: SessionState::Active,
                    },
                );
                send_response(
                    responses,
                    CommandResponse::success(ResponseKind::Opened, id, &session),
                )
                .await?;
            }
            CommandRequest::Exec {
                id,
                session,
                command,
                timeout_ms,
                generation,
            } => {
                let session = match SessionId::parse(&session) {
                    Ok(session) => session,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session),
                                ErrorCode::InvalidRequest,
                                error,
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                let deadline = match request_timeout(timeout_ms) {
                    Ok(deadline) => deadline,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::InvalidRequest,
                                error,
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                let Some(entry) = sessions.entries.get(&session) else {
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::SessionNotOpen,
                            "session is not open",
                        ),
                    )
                    .await?;
                    continue;
                };
                match &entry.state {
                    SessionState::Active => {}
                    SessionState::Closing | SessionState::Aborting { id: _ } => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::SessionClosing,
                                "session is closing",
                            ),
                        )
                        .await?;
                        continue;
                    }
                }
                if entry.requests.capacity() <= 1 {
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::CapacityExceeded,
                            "session command queue is full",
                        ),
                    )
                    .await?;
                    continue;
                }
                entry
                    .requests
                    .try_send(SessionRequest::Execute {
                        id,
                        command,
                        deadline,
                        generation,
                    })
                    .map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            format!("session worker rejected command: {error}"),
                        )
                    })?;
            }
            CommandRequest::Terminal {
                id,
                session,
                action,
                data,
                rows,
                columns,
                generation,
            } => {
                let session = SessionId(session);
                let request = SessionRequest::Terminal {
                    id: id.clone(),
                    action,
                    data,
                    rows,
                    columns,
                    generation,
                };
                let error = match sessions.entries.get(&session) {
                    Some(entry) => entry
                        .requests
                        .try_send(request)
                        .err()
                        .map(|error| error.to_string()),
                    None => Some("session is not open".into()),
                };
                if let Some(error) = error {
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0),
                            ErrorCode::InvalidRequest,
                            error,
                        ),
                    )
                    .await?;
                }
            }
            CommandRequest::Close { id, session } => {
                let session = match SessionId::parse(&session) {
                    Ok(session) => session,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session),
                                ErrorCode::InvalidRequest,
                                error,
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                let Some(entry) = sessions.entries.get_mut(&session) else {
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::SessionNotOpen,
                            "session is not open",
                        ),
                    )
                    .await?;
                    continue;
                };
                match &entry.state {
                    SessionState::Active => {}
                    SessionState::Closing | SessionState::Aborting { id: _ } => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::SessionClosing,
                                "session is already closing",
                            ),
                        )
                        .await?;
                        continue;
                    }
                }
                entry
                    .requests
                    .try_send(SessionRequest::Close { id: Some(id) })
                    .map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            format!("session worker rejected close: {error}"),
                        )
                    })?;
                entry.state = SessionState::Closing;
            }
            CommandRequest::Abort { id, session } => {
                let session = match SessionId::parse(&session) {
                    Ok(session) => session,
                    Err(error) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session),
                                ErrorCode::InvalidRequest,
                                error,
                            ),
                        )
                        .await?;
                        continue;
                    }
                };
                let Some(entry) = sessions.entries.get_mut(&session) else {
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::SessionNotOpen,
                            "session is not open",
                        ),
                    )
                    .await?;
                    continue;
                };
                match &entry.state {
                    SessionState::Active => {}
                    SessionState::Closing | SessionState::Aborting { id: _ } => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::SessionClosing,
                                "session is already closing",
                            ),
                        )
                        .await?;
                        continue;
                    }
                }
                let Some(abort) = entry.abort.take() else {
                    send_response(
                        responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::Internal,
                            "session abort channel is unavailable",
                        ),
                    )
                    .await?;
                    return Err(io::Error::other("active session has no abort sender"));
                };
                match abort.send(()) {
                    Ok(()) => entry.state = SessionState::Aborting { id },
                    Err(()) => {
                        send_response(
                            responses,
                            CommandResponse::request_error(
                                Some(id),
                                Some(session.0.clone()),
                                ErrorCode::Internal,
                                "session could not be aborted",
                            ),
                        )
                        .await?;
                        return Err(io::Error::other(
                            "session worker exited before receiving abort",
                        ));
                    }
                }
            }
            CommandRequest::Shutdown => return Ok(ProtocolEnd::Shutdown),
        }
    }
}

fn combine(primary: io::Result<()>, cleanup: io::Result<()>) -> io::Result<()> {
    match (primary, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(error)) => Err(error),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup_error)) => {
            eprintln!("session cleanup also failed: {cleanup_error}");
            Err(error)
        }
    }
}

async fn run_with_limits<R, W, F>(
    input: R,
    output: W,
    workspace_root: PathBuf,
    actor_root: PathBuf,
    command_factory: F,
    limits: ProtocolLimits,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
    F: Fn(&Path, &Path) -> io::Result<Command>,
{
    if limits.max_sessions == 0
        || limits.session_queue_capacity == 0
        || limits.response_queue_capacity == 0
        || limits.max_line_bytes == 0
        || limits.session_queue_capacity == usize::MAX
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "protocol limits must be greater than zero",
        ));
    }
    let workspace_root = workspace_root.canonicalize()?;
    let actor_root = actor_root.canonicalize()?;
    let (responses, response_receiver) = mpsc::channel(limits.response_queue_capacity);
    let writer = tokio::spawn(write_responses(output, response_receiver));
    let mut sessions = Sessions::new();
    let mut input = BufReader::new(input);
    let negotiation = negotiate(&mut input, limits, &responses).await;
    let operation = match negotiation {
        Ok(Negotiation::Accepted) => {
            run_requests(
                &mut input,
                &workspace_root,
                &actor_root,
                &command_factory,
                limits,
                &responses,
                &mut sessions,
            )
            .await
        }
        Ok(Negotiation::Rejected) => Ok(ProtocolEnd::ProtocolError),
        Err(error) => Err(error),
    };
    let cleanup = stop_sessions(&mut sessions.entries, &responses).await;
    let acknowledgement = match (&operation, &cleanup) {
        (Ok(ProtocolEnd::Shutdown), Ok(())) => {
            send_response(&responses, CommandResponse::shutdown_complete()).await
        }
        (Ok(ProtocolEnd::InputClosed), Ok(())) => Ok(()),
        (Ok(ProtocolEnd::ProtocolError), Ok(())) => Ok(()),
        (Ok(ProtocolEnd::Shutdown), Err(_error)) => Ok(()),
        (Ok(ProtocolEnd::InputClosed), Err(_error)) => Ok(()),
        (Ok(ProtocolEnd::ProtocolError), Err(_error)) => Ok(()),
        (Err(_error), Ok(())) => Ok(()),
        (Err(_error), Err(_cleanup_error)) => Ok(()),
    };
    let operation = match operation {
        Ok(ProtocolEnd::InputClosed) => Ok(()),
        Ok(ProtocolEnd::ProtocolError) => Ok(()),
        Ok(ProtocolEnd::Shutdown) => Ok(()),
        Err(error) => Err(error),
    };
    drop(responses);
    let writer = match writer.await {
        Ok(result) => result,
        Err(error) => Err(io::Error::other(error)),
    };
    combine(
        combine(combine(operation, cleanup), acknowledgement),
        writer,
    )
}

pub(crate) async fn run<R, W, F>(
    input: R,
    output: W,
    workspace_root: PathBuf,
    actor_root: PathBuf,
    command_factory: F,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
    F: Fn(&Path, &Path) -> io::Result<Command>,
{
    run_with_limits(
        input,
        output,
        workspace_root,
        actor_root,
        command_factory,
        ProtocolLimits::default(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::BASH_EXECUTABLE;
    use std::{
        fs,
        os::unix::fs::symlink,
        path::{Path, PathBuf},
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        process::Command,
    };

    const V1_HAPPY_PATH_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":1}\n\
{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"agent\",\"command\":\"printf 42\"}\n\
{\"type\":\"close\",\"id\":\"3\",\"session\":\"agent\"}\n\
{\"type\":\"shutdown\"}\n";

    const V1_UNSUPPORTED_VERSION_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":2}\n";
    const V1_HELLO_REQUEST: &[u8] = b"{\"type\":\"hello\",\"version\":1}\n";
    const V1_ERROR_RECOVERY_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":1}\r\n\
{\"type\":\"open\",\"id\":\"bad\",\"session\":\"../agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\r\n\
{\"type\":\"exec\",\"id\":\"missing\",\"session\":\"agent\",\"command\":\":\"}\r\n\
{\"type\":\"shutdown\"}\r\n";
    const V1_ABORT_REQUESTS: &[u8] = b"{\"type\":\"hello\",\"version\":1}\n\
{\"type\":\"open\",\"id\":\"open\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"active\",\"session\":\"agent\",\"command\":\"sleep 30; touch active-finished\"}\n\
{\"type\":\"exec\",\"id\":\"queued\",\"session\":\"agent\",\"command\":\"touch queued-ran\"}\n\
{\"type\":\"abort\",\"id\":\"abort\",\"session\":\"agent\"}\n\
{\"type\":\"shutdown\"}\n";

    struct TestDirectory {
        root: PathBuf,
    }

    impl TestDirectory {
        fn create() -> Self {
            let parent = std::env::temp_dir().canonicalize().unwrap();
            let process = std::process::id();
            for suffix in 0..u16::MAX {
                let root = parent.join(format!("minimal-nfs-protocol-test-{process}-{suffix}"));
                match fs::create_dir(&root) {
                    Ok(()) => return Self { root },
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("could not create test directory: {error}"),
                }
            }
            panic!("could not allocate a test directory");
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let Self { root } = self;
            let _result = fs::remove_dir_all(root);
        }
    }

    fn test_shell_command(workspace: &Path, actor: &Path) -> io::Result<Command> {
        let mut command = Command::new(BASH_EXECUTABLE);
        command
            .env_clear()
            .arg("--noprofile")
            .arg("--norc")
            .current_dir(workspace)
            .env("HOME", workspace)
            .env("HISTFILE", "/dev/null")
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("SHELL", BASH_EXECUTABLE)
            .env("TMPDIR", workspace)
            .env("ACTOR_VIEW", actor);
        Ok(command)
    }

    fn create_workspace(root: &Path, name: &str) -> PathBuf {
        let workspace = root.join(name);
        fs::create_dir(&workspace).unwrap();
        workspace
    }

    fn create_actor_view(actors: &Path, name: &str) -> PathBuf {
        let actor = actors.join(name);
        fs::create_dir_all(&actor).unwrap();
        fs::write(actor.join("help"), b"help\n").unwrap();
        fs::write(actor.join("self"), format!("{name}\n")).unwrap();
        actor
    }

    fn create_skill_index(actor: &Path) {
        let skills = actor.join("skills");
        fs::create_dir_all(&skills).unwrap();
        fs::write(skills.join("help"), b"No skills are available.\n").unwrap();
    }

    fn create_actor(root: &Path, name: &str) -> PathBuf {
        let actors = root.join("actors");
        fs::create_dir_all(&actors).unwrap();
        let actor = create_actor_view(&actors, name);
        create_skill_index(&actor);
        actor
    }

    async fn run_protocol_exact(
        root: &Path,
        requests: &[u8],
        limits: ProtocolLimits,
    ) -> Vec<CommandResponse> {
        create_actor(root, "p-42");
        let actor_root = root.join("actors");
        let (mut request_writer, request_reader) = tokio::io::duplex(64 * 1024);
        let (response_writer, mut response_reader) = tokio::io::duplex(64 * 1024);
        let protocol = run_with_limits(
            request_reader,
            response_writer,
            root.to_path_buf(),
            actor_root,
            test_shell_command,
            limits,
        );
        let client = async {
            request_writer.write_all(requests).await.unwrap();
            request_writer.shutdown().await.unwrap();
            let mut output = Vec::new();
            response_reader.read_to_end(&mut output).await.unwrap();
            output
        };

        let (protocol_result, output) = tokio::join!(protocol, client);

        protocol_result.unwrap();
        let output = String::from_utf8(output).unwrap();
        let mut responses = Vec::new();
        for line in output.lines() {
            responses.push(serde_json::from_str::<CommandResponse>(line).unwrap());
        }
        responses
    }

    async fn run_protocol(
        root: &Path,
        requests: &[u8],
        limits: ProtocolLimits,
    ) -> Vec<CommandResponse> {
        let mut transcript = V1_HELLO_REQUEST.to_vec();
        transcript.extend_from_slice(requests);
        run_protocol_exact(root, &transcript, limits).await
    }

    async fn run_protocol_with_defaults(root: &Path, requests: &[u8]) -> Vec<CommandResponse> {
        run_protocol(root, requests, ProtocolLimits::default()).await
    }

    fn response<'a>(responses: &'a [CommandResponse], id: &str) -> &'a CommandResponse {
        for response in responses {
            if response.id.as_deref() == Some(id) {
                return response;
            }
        }
        panic!("response {id} was not found");
    }

    #[tokio::test]
    async fn protocol_v1_happy_path_matches_the_canonical_vector() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");

        let responses =
            run_protocol_exact(root, V1_HAPPY_PATH_REQUESTS, ProtocolLimits::default()).await;
        let mut actual = Vec::new();
        for response in responses {
            actual.push(serde_json::to_value(response).unwrap());
        }
        let expected = [
            serde_json::json!({
                "type": "ready",
                "version": 1,
                "limits": {
                    "max_sessions": 16,
                    "max_queued_commands_per_session": 4,
                    "max_request_bytes": 262144,
                    "max_output_bytes": 4194304,
                    "default_timeout_ms": 300000,
                    "max_timeout_ms": 900000
                }
            }),
            serde_json::json!({"type": "opened", "id": "1", "session": "agent"}),
            serde_json::json!({
                "type": "result",
                "id": "2",
                "session": "agent",
                "exit_code": 0,
                "output": "42"
            }),
            serde_json::json!({"type": "closed", "id": "3", "session": "agent"}),
            serde_json::json!({"type": "shutdown_complete"}),
        ];

        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn protocol_v1_rejects_an_unsupported_version_with_a_stable_code() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;

        let responses = run_protocol_exact(
            root,
            V1_UNSUPPORTED_VERSION_REQUESTS,
            ProtocolLimits::default(),
        )
        .await;
        let mut actual = Vec::new();
        for response in responses {
            actual.push(serde_json::to_value(response).unwrap());
        }

        assert_eq!(
            actual,
            [serde_json::json!({
                "type": "error",
                "code": "unsupported_version",
                "error": "unsupported protocol version 2"
            })]
        );
    }

    #[tokio::test]
    async fn protocol_v1_error_recovery_matches_the_canonical_vector() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");

        let responses =
            run_protocol_exact(root, V1_ERROR_RECOVERY_REQUESTS, ProtocolLimits::default()).await;

        assert_eq!(responses.len(), 4);
        assert_eq!(responses[0].kind, ResponseKind::Ready);
        assert_eq!(
            response(&responses, "bad").code,
            Some(ErrorCode::InvalidRequest)
        );
        assert_eq!(
            response(&responses, "missing").code,
            Some(ErrorCode::SessionNotOpen)
        );
        assert_eq!(responses[3].kind, ResponseKind::ShutdownComplete);
    }

    #[tokio::test]
    async fn protocol_v1_handshake_errors_are_terminal() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        let missing =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";
        let repeated = b"{\"type\":\"hello\",\"version\":1}\n\
{\"type\":\"hello\",\"version\":1}\n\
{\"type\":\"open\",\"id\":\"ignored\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";
        let unknown_field = b"{\"type\":\"hello\",\"version\":1,\"extra\":true}\n";

        for requests in [
            missing.as_slice(),
            repeated.as_slice(),
            unknown_field.as_slice(),
        ] {
            let responses = run_protocol_exact(root, requests, ProtocolLimits::default()).await;
            assert_eq!(responses.last().unwrap().kind, ResponseKind::Error);
            assert_eq!(
                responses.last().unwrap().code,
                Some(ErrorCode::InvalidRequest)
            );
            for response in &responses {
                assert_ne!(response.id.as_deref(), Some("ignored"));
            }
        }
    }

    #[tokio::test]
    async fn protocol_v1_defines_non_utf8_command_output() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        let requests =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"binary\",\"session\":\"agent\",\"command\":\"printf '\\\\377'\"}\n";

        let responses = run_protocol_with_defaults(root, requests).await;

        assert_eq!(response(&responses, "binary").output, "\u{fffd}");
    }

    #[tokio::test]
    async fn protocol_v1_rejects_unknown_lifecycle_fields_without_closing() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        let requests = b"{\"type\":\"open\",\"id\":\"bad\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\",\"extra\":true}\n\
{\"type\":\"open\",\"id\":\"good\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";

        let responses = run_protocol_with_defaults(root, requests).await;

        assert_eq!(responses[1].id, None);
        assert_eq!(responses[1].code, Some(ErrorCode::InvalidRequest));
        assert_eq!(response(&responses, "good").kind, ResponseKind::Opened);
    }

    #[tokio::test]
    async fn protocol_v1_requires_an_available_actor_view() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        let incomplete = root.join("actors").join("incomplete");
        fs::create_dir_all(&incomplete).unwrap();
        fs::write(incomplete.join("self"), b"incomplete\n").unwrap();
        let requests = b"{\"type\":\"open\",\"id\":\"missing-field\",\"session\":\"missing-field\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"invalid\",\"session\":\"invalid\",\"actor\":\"../p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"missing\",\"session\":\"missing\",\"actor\":\"absent\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"incomplete\",\"session\":\"incomplete\",\"actor\":\"incomplete\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"good\",\"session\":\"good\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";

        let responses = run_protocol_with_defaults(root, requests).await;

        assert_eq!(responses[1].id, None);
        assert_eq!(responses[1].code, Some(ErrorCode::InvalidRequest));
        assert_eq!(
            response(&responses, "invalid").code,
            Some(ErrorCode::InvalidRequest)
        );
        assert_eq!(
            response(&responses, "missing").code,
            Some(ErrorCode::ActorUnavailable)
        );
        assert_eq!(
            response(&responses, "incomplete").code,
            Some(ErrorCode::ActorUnavailable)
        );
        assert_eq!(response(&responses, "good").kind, ResponseKind::Opened);
    }

    #[tokio::test]
    async fn open_passes_the_selected_actor_view_to_the_shell() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        let requests = b"{\"type\":\"open\",\"id\":\"open\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"view\",\"session\":\"agent\",\"command\":\"printf '%s' \\\"$ACTOR_VIEW\\\"\"}\n";

        let responses = run_protocol_with_defaults(root, requests).await;

        assert_eq!(
            response(&responses, "view").output,
            root.join("actors").join("p-42").to_string_lossy()
        );
    }

    #[tokio::test]
    async fn sessions_can_select_distinct_or_shared_actor_views() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        create_workspace(root, "beta");
        create_workspace(root, "gamma");
        create_actor(root, "p-73");
        let requests = b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-73\",\"workspace\":\"beta\"}\n\
{\"type\":\"open\",\"id\":\"3\",\"session\":\"gamma\",\"actor\":\"p-42\",\"workspace\":\"gamma\"}\n\
{\"type\":\"exec\",\"id\":\"4\",\"session\":\"alpha\",\"command\":\"printf '%s' \\\"$ACTOR_VIEW\\\"\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"beta\",\"command\":\"printf '%s' \\\"$ACTOR_VIEW\\\"\"}\n\
{\"type\":\"exec\",\"id\":\"6\",\"session\":\"gamma\",\"command\":\"printf '%s' \\\"$ACTOR_VIEW\\\"\"}\n";

        let responses = run_protocol_with_defaults(root, requests).await;

        let p_42 = root.join("actors").join("p-42");
        let p_73 = root.join("actors").join("p-73");
        assert_eq!(response(&responses, "4").output, p_42.to_string_lossy());
        assert_eq!(response(&responses, "5").output, p_73.to_string_lossy());
        assert_eq!(response(&responses, "6").output, p_42.to_string_lossy());
    }

    #[tokio::test]
    async fn execution_is_fenced_when_a_new_generation_has_run() {
        let root = TestDirectory::create();
        create_workspace(&root.root, "alpha");
        let responses = run_protocol_with_defaults(
            &root.root,
            br#"{"type":"open","id":"open","session":"one","actor":"p-42","workspace":"alpha"}
{"type":"exec","id":"new","session":"one","command":"printf current","generation":4}
{"type":"exec","id":"stale","session":"one","command":"touch stale","generation":3}
{"type":"exec","id":"next","session":"one","command":"test ! -e stale","generation":4}
{"type":"shutdown"}
"#,
        )
        .await;
        assert_eq!(response(&responses, "new").output.as_str(), "current");
        assert!(
            response(&responses, "stale")
                .error
                .as_deref()
                .unwrap()
                .contains("stale shell ownership")
        );
        assert_eq!(response(&responses, "next").exit_code, Some(0));
    }

    #[tokio::test]
    async fn sessions_preserve_independent_shell_state() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        let alpha = create_workspace(root, "alpha");
        let beta = create_workspace(root, "beta");
        fs::create_dir(alpha.join("nested")).unwrap();
        let requests = b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n\
{\"type\":\"exec\",\"id\":\"3\",\"session\":\"alpha\",\"command\":\"export VALUE=alpha; cd nested\"}\n\
{\"type\":\"exec\",\"id\":\"4\",\"session\":\"beta\",\"command\":\"printf '%s\\\\n' \\\"${VALUE-unset}\\\"; pwd -P\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"alpha\",\"command\":\"printf '%s\\\\n' \\\"$VALUE\\\"; pwd -P\"}\n";

        let responses = run_protocol_with_defaults(root, requests).await;

        assert_eq!(response(&responses, "1").kind, ResponseKind::Opened);
        assert_eq!(response(&responses, "2").kind, ResponseKind::Opened);
        assert_eq!(
            response(&responses, "4").output,
            format!("unset\n{}\n", beta.display())
        );
        assert_eq!(
            response(&responses, "5").output,
            format!("alpha\n{}\n", alpha.join("nested").display())
        );
    }

    #[tokio::test]
    async fn slow_session_does_not_block_another_session() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        create_workspace(root, "beta");
        let requests =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n\
{\"type\":\"exec\",\"id\":\"slow\",\"session\":\"alpha\",\"command\":\"sleep 0.2; printf slow\"}\n\
{\"type\":\"exec\",\"id\":\"fast\",\"session\":\"beta\",\"command\":\"printf fast\"}\n";

        let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

        let mut fast = None;
        let mut slow = None;
        for (index, response) in responses.iter().enumerate() {
            match response.id.as_deref() {
                Some("fast") => fast = Some(index),
                Some("slow") => slow = Some(index),
                Some(_) => {}
                None => {}
            }
        }
        assert!(fast.unwrap() < slow.unwrap());
    }

    #[tokio::test]
    async fn commands_remain_ordered_within_a_session() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        let requests =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"alpha\",\"command\":\"sleep 0.05; printf first > ordered\"}\n\
{\"type\":\"exec\",\"id\":\"3\",\"session\":\"alpha\",\"command\":\"cat ordered\"}\n";

        let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

        assert_eq!(response(&responses, "2").exit_code, Some(0));
        assert_eq!(response(&responses, "3").output, "first");
    }

    #[tokio::test]
    async fn terminal_failure_is_local_to_one_session() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        create_workspace(root, "beta");
        let requests =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n\
{\"type\":\"exec\",\"id\":\"3\",\"session\":\"alpha\",\"command\":\"exit\"}\n\
{\"type\":\"exec\",\"id\":\"4\",\"session\":\"beta\",\"command\":\"printf alive\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"alpha\",\"command\":\"printf impossible\"}\n";

        let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

        assert_eq!(response(&responses, "4").output, "alive");
        assert_eq!(response(&responses, "4").exit_code, Some(0));
        assert!(response(&responses, "3").terminal);
        assert_eq!(response(&responses, "3").code, None);
        assert!(response(&responses, "5").terminal);
    }

    #[tokio::test]
    async fn abort_terminates_active_and_queued_commands_before_shutdown() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        let alpha = create_workspace(root, "alpha");

        let responses = tokio::time::timeout(
            Duration::from_secs(2),
            run_protocol_exact(root, V1_ABORT_REQUESTS, ProtocolLimits::default()),
        )
        .await
        .expect("abort did not stop the session");

        assert_eq!(responses.len(), 6);
        assert_eq!(responses[2].id.as_deref(), Some("active"));
        assert_eq!(responses[3].id.as_deref(), Some("queued"));
        assert_eq!(responses[4].id.as_deref(), Some("abort"));
        for id in ["active", "queued"] {
            let result = response(&responses, id);
            assert_eq!(result.kind, ResponseKind::Result);
            assert_eq!(result.error.as_deref(), Some("session aborted"));
            assert!(result.terminal);
        }
        assert_eq!(response(&responses, "abort").kind, ResponseKind::Aborted);
        assert_eq!(
            responses.last().unwrap().kind,
            ResponseKind::ShutdownComplete
        );
        assert!(!alpha.join("active-finished").exists());
        assert!(!alpha.join("queued-ran").exists());
    }

    #[tokio::test]
    async fn abort_acknowledgement_allows_a_fresh_session() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        create_actor(root, "p-42");
        let first_requests =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"agent\",\"command\":\"sleep 30\"}\n\
{\"type\":\"abort\",\"id\":\"3\",\"session\":\"agent\"}\n";
        let second_requests =
            b"{\"type\":\"open\",\"id\":\"4\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"agent\",\"command\":\"printf fresh\"}\n\
{\"type\":\"shutdown\"}\n";
        let (mut request_writer, request_reader) = tokio::io::duplex(64 * 1024);
        let (response_writer, response_reader) = tokio::io::duplex(64 * 1024);
        let protocol = run(
            request_reader,
            response_writer,
            root.to_path_buf(),
            root.join("actors"),
            test_shell_command,
        );
        let client = async {
            request_writer.write_all(V1_HELLO_REQUEST).await.unwrap();
            request_writer.write_all(first_requests).await.unwrap();
            let mut response_reader = BufReader::new(response_reader);
            let mut output = String::new();
            for _index in 0..4 {
                response_reader.read_line(&mut output).await.unwrap();
            }
            request_writer.write_all(second_requests).await.unwrap();
            request_writer.shutdown().await.unwrap();
            response_reader.read_to_string(&mut output).await.unwrap();
            output
        };

        let (protocol_result, output) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(protocol, client)
        })
        .await
        .expect("abort acknowledgement did not release the workspace");

        protocol_result.unwrap();
        let mut responses = Vec::new();
        for line in output.lines() {
            responses.push(serde_json::from_str::<CommandResponse>(line).unwrap());
        }
        assert_eq!(
            response(&responses, "2").error.as_deref(),
            Some("session aborted")
        );
        assert_eq!(response(&responses, "3").kind, ResponseKind::Aborted);
        assert_eq!(response(&responses, "4").kind, ResponseKind::Opened);
        assert_eq!(response(&responses, "5").output, "fresh");
    }

    #[tokio::test]
    async fn abort_is_distinct_from_graceful_close() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        let requests =
            b"{\"type\":\"abort\",\"id\":\"missing\",\"session\":\"agent\"}\n\
{\"type\":\"open\",\"id\":\"open\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"slow\",\"session\":\"agent\",\"command\":\"sleep 0.2; printf finished\"}\n\
{\"type\":\"close\",\"id\":\"close\",\"session\":\"agent\"}\n\
{\"type\":\"abort\",\"id\":\"late\",\"session\":\"agent\"}\n\
{\"type\":\"shutdown\"}\n";

        let responses = run_protocol_with_defaults(root, requests).await;

        assert_eq!(
            response(&responses, "missing").code,
            Some(ErrorCode::SessionNotOpen)
        );
        assert_eq!(
            response(&responses, "late").code,
            Some(ErrorCode::SessionClosing)
        );
        assert_eq!(response(&responses, "slow").output, "finished");
        assert_eq!(response(&responses, "close").kind, ResponseKind::Closed);
    }

    #[tokio::test]
    async fn abort_rejects_later_session_requests() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        let requests =
            b"{\"type\":\"open\",\"id\":\"open\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"active\",\"session\":\"agent\",\"command\":\"sleep 30\"}\n\
{\"type\":\"abort\",\"id\":\"abort\",\"session\":\"agent\"}\n\
{\"type\":\"exec\",\"id\":\"exec\",\"session\":\"agent\",\"command\":\":\"}\n\
{\"type\":\"close\",\"id\":\"close\",\"session\":\"agent\"}\n\
{\"type\":\"abort\",\"id\":\"again\",\"session\":\"agent\"}\n\
{\"type\":\"shutdown\"}\n";

        let responses = tokio::time::timeout(
            Duration::from_secs(2),
            run_protocol(root, requests, ProtocolLimits::default()),
        )
        .await
        .expect("abort did not stop the session");

        for id in ["exec", "close", "again"] {
            assert_eq!(
                response(&responses, id).code,
                Some(ErrorCode::SessionClosing)
            );
        }
    }

    #[tokio::test]
    async fn close_allows_a_clean_reopen_after_acknowledgement() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        create_actor(root, "p-42");
        let first_requests =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"agent\",\"command\":\"export VALUE=old\"}\n\
{\"type\":\"close\",\"id\":\"3\",\"session\":\"agent\"}\n";
        let second_requests = b"{\"type\":\"open\",\"id\":\"4\",\"session\":\"agent\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"5\",\"session\":\"agent\",\"command\":\"printf '%s' \\\"${VALUE-unset}\\\"\"}\n\
{\"type\":\"shutdown\"}\n";
        let (mut request_writer, request_reader) = tokio::io::duplex(64 * 1024);
        let (response_writer, response_reader) = tokio::io::duplex(64 * 1024);
        let protocol = run(
            request_reader,
            response_writer,
            root.to_path_buf(),
            root.join("actors"),
            test_shell_command,
        );
        let client = async {
            request_writer.write_all(V1_HELLO_REQUEST).await.unwrap();
            request_writer.write_all(first_requests).await.unwrap();
            let mut response_reader = BufReader::new(response_reader);
            let mut output = String::new();
            for _index in 0..4 {
                response_reader.read_line(&mut output).await.unwrap();
            }
            request_writer.write_all(second_requests).await.unwrap();
            request_writer.shutdown().await.unwrap();
            response_reader.read_to_string(&mut output).await.unwrap();
            output
        };

        let (protocol_result, output) = tokio::join!(protocol, client);

        protocol_result.unwrap();
        let mut responses = Vec::new();
        for line in output.lines() {
            responses.push(serde_json::from_str::<CommandResponse>(line).unwrap());
        }

        assert_eq!(response(&responses, "3").kind, ResponseKind::Closed);
        assert_eq!(response(&responses, "4").kind, ResponseKind::Opened);
        assert_eq!(response(&responses, "5").output, "unset");
    }

    #[tokio::test]
    async fn closing_a_slow_session_does_not_block_another_session() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        create_workspace(root, "beta");
        let requests =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n\
{\"type\":\"exec\",\"id\":\"slow\",\"session\":\"alpha\",\"command\":\"sleep 0.2; printf slow\"}\n\
{\"type\":\"close\",\"id\":\"close\",\"session\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"fast\",\"session\":\"beta\",\"command\":\"printf fast\"}\n";

        let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

        let mut fast = None;
        let mut slow = None;
        let mut close = None;
        for (index, response) in responses.iter().enumerate() {
            match response.id.as_deref() {
                Some("fast") => fast = Some(index),
                Some("slow") => slow = Some(index),
                Some("close") => close = Some(index),
                Some(_) => {}
                None => {}
            }
        }
        assert!(fast.unwrap() < slow.unwrap());
        assert!(slow.unwrap() < close.unwrap());
    }

    #[tokio::test]
    async fn session_count_and_active_workspace_are_bounded() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        create_workspace(root, "beta");
        let requests =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"2\",\"session\":\"alias\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"open\",\"id\":\"3\",\"session\":\"beta\",\"actor\":\"p-42\",\"workspace\":\"beta\"}\n";
        let limits = ProtocolLimits {
            max_sessions: 1,
            session_queue_capacity: 4,
            response_queue_capacity: 8,
            max_line_bytes: 4096,
        };

        let responses = run_protocol(root, requests, limits).await;

        assert!(
            response(&responses, "2")
                .error
                .as_ref()
                .unwrap()
                .contains("workspace")
        );
        assert_eq!(
            response(&responses, "2").code,
            Some(ErrorCode::WorkspaceInUse)
        );
        assert!(
            response(&responses, "3")
                .error
                .as_ref()
                .unwrap()
                .contains("maximum")
        );
        assert_eq!(
            response(&responses, "3").code,
            Some(ErrorCode::CapacityExceeded)
        );
    }

    #[tokio::test]
    async fn shutdown_drains_commands_that_were_already_accepted() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        let alpha = create_workspace(root, "alpha");
        let requests =
            b"{\"type\":\"open\",\"id\":\"1\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n\
{\"type\":\"exec\",\"id\":\"2\",\"session\":\"alpha\",\"command\":\"sleep 0.05; touch drained\"}\n\
{\"type\":\"shutdown\"}\n";

        let responses = run_protocol(root, requests, ProtocolLimits::default()).await;

        assert_eq!(response(&responses, "2").exit_code, Some(0));
        assert!(alpha.join("drained").is_file());
    }

    #[test]
    fn identifiers_and_workspaces_reject_ambiguous_paths() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        let alpha = create_workspace(root, "alpha");
        symlink(&alpha, root.join("alias")).unwrap();

        assert!(SessionId::parse("agent-a").is_ok());
        assert!(SessionId::parse("").is_err());
        assert!(SessionId::parse("../agent").is_err());
        assert!(WorkspaceName::parse("alpha").is_ok());
        assert!(WorkspaceName::parse("..").is_err());
        for invalid in [
            "/alpha",
            "alpha/../beta",
            "alpha//beta",
            "./alpha",
            "alpha/",
            "a\0b",
        ] {
            assert!(WorkspaceName::parse(invalid).is_err(), "{invalid:?}");
        }
        fs::create_dir_all(root.join("nested/My project")).unwrap();
        assert!(
            select_workspace(root, &WorkspaceName::parse("nested/My project").unwrap()).is_ok()
        );
        let outside = TestDirectory::create();
        symlink(outside.root.as_path(), root.join("escape")).unwrap();
        fs::create_dir(outside.root.as_path().join("child")).unwrap();
        assert!(select_workspace(root, &WorkspaceName::parse("escape/child").unwrap()).is_err());
        assert!(select_workspace(root, &WorkspaceName::parse("alpha").unwrap()).is_ok());
        assert!(select_workspace(root, &WorkspaceName::parse("alias").unwrap()).is_err());
    }

    #[test]
    fn actors_require_complete_direct_child_views() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        let actors = root.join("actors");
        fs::create_dir(&actors).unwrap();
        let actor = create_actor_view(&actors, "p-42");
        create_skill_index(&actor);

        assert!(ActorId::parse("p-42").is_ok());
        assert!(ActorId::parse("").is_err());
        assert!(ActorId::parse("../p-42").is_err());
        assert_eq!(
            select_actor(&actors, &ActorId::parse("p-42").unwrap()).unwrap(),
            actor
        );

        let incomplete = actors.join("incomplete");
        fs::create_dir(&incomplete).unwrap();
        fs::write(incomplete.join("self"), b"incomplete\n").unwrap();
        assert!(select_actor(&actors, &ActorId::parse("incomplete").unwrap()).is_err());

        fs::write(actors.join("regular"), b"not a directory").unwrap();
        assert!(select_actor(&actors, &ActorId::parse("regular").unwrap()).is_err());

        let linked_file = actors.join("linked-file");
        fs::create_dir(&linked_file).unwrap();
        symlink(actor.join("help"), linked_file.join("help")).unwrap();
        fs::write(linked_file.join("self"), b"linked-file\n").unwrap();
        create_skill_index(&linked_file);
        assert!(select_actor(&actors, &ActorId::parse("linked-file").unwrap()).is_err());

        create_actor_view(&actors, "missing-skills");
        assert!(select_actor(&actors, &ActorId::parse("missing-skills").unwrap()).is_err());

        let regular_skills = create_actor_view(&actors, "regular-skills");
        fs::write(regular_skills.join("skills"), b"not a directory").unwrap();
        assert!(select_actor(&actors, &ActorId::parse("regular-skills").unwrap()).is_err());

        let linked_skills = create_actor_view(&actors, "linked-skills");
        symlink(actor.join("skills"), linked_skills.join("skills")).unwrap();
        assert!(select_actor(&actors, &ActorId::parse("linked-skills").unwrap()).is_err());

        let missing_skill_help = create_actor_view(&actors, "missing-skill-help");
        fs::create_dir(missing_skill_help.join("skills")).unwrap();
        assert!(select_actor(&actors, &ActorId::parse("missing-skill-help").unwrap()).is_err());

        let directory_skill_help = create_actor_view(&actors, "directory-skill-help");
        fs::create_dir(directory_skill_help.join("skills")).unwrap();
        fs::create_dir(directory_skill_help.join("skills/help")).unwrap();
        assert!(select_actor(&actors, &ActorId::parse("directory-skill-help").unwrap()).is_err());

        let linked_skill_help = create_actor_view(&actors, "linked-skill-help");
        fs::create_dir(linked_skill_help.join("skills")).unwrap();
        symlink(
            actor.join("skills/help"),
            linked_skill_help.join("skills/help"),
        )
        .unwrap();
        assert!(select_actor(&actors, &ActorId::parse("linked-skill-help").unwrap()).is_err());

        symlink(&actor, actors.join("alias")).unwrap();
        assert!(select_actor(&actors, &ActorId::parse("alias").unwrap()).is_err());
        assert!(select_actor(&actors, &ActorId::parse("missing").unwrap()).is_err());
    }

    #[tokio::test]
    async fn malformed_and_oversized_lines_are_non_terminal() {
        let directory = TestDirectory::create();
        let TestDirectory { root } = &directory;
        create_workspace(root, "alpha");
        let requests = b"{not json\n0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789\n\
{\"type\":\"open\",\"id\":\"ok\",\"session\":\"alpha\",\"actor\":\"p-42\",\"workspace\":\"alpha\"}\n";
        let limits = ProtocolLimits {
            max_sessions: 1,
            session_queue_capacity: 2,
            response_queue_capacity: 4,
            max_line_bytes: 128,
        };

        let responses = run_protocol(root, requests, limits).await;

        assert_eq!(responses.len(), 4);
        assert!(
            responses[1]
                .error
                .as_ref()
                .unwrap()
                .contains("invalid request")
        );
        assert_eq!(responses[1].code, Some(ErrorCode::InvalidRequest));
        assert!(
            responses[2]
                .error
                .as_ref()
                .unwrap()
                .contains("line exceeds")
        );
        assert_eq!(responses[2].code, Some(ErrorCode::InvalidRequest));
        assert_eq!(response(&responses, "ok").kind, ResponseKind::Opened);
    }

    #[test]
    fn request_timeout_applies_defaults_and_bounds() {
        assert_eq!(
            request_timeout(None).unwrap(),
            Duration::from_millis(DEFAULT_TIMEOUT_MS)
        );
        assert_eq!(
            request_timeout(Some(MAX_TIMEOUT_MS)).unwrap(),
            Duration::from_millis(MAX_TIMEOUT_MS)
        );
        assert_eq!(
            request_timeout(Some(0)).unwrap_err(),
            "timeout_ms must be greater than zero"
        );
        assert_eq!(
            request_timeout(Some(MAX_TIMEOUT_MS + 1)).unwrap_err(),
            format!("timeout_ms cannot exceed {MAX_TIMEOUT_MS}")
        );
    }
}
