//! The guest executor's request loop: it reads requests from the host,
//! opens and routes sessions, and shuts them all down when input ends, so the
//! host can drive many sandboxed shells over one stream.

mod input;
mod request;
mod session;
mod wire;

use crate::shell::{LaunchOptions, PersistentShell, ShellMode};
use input::{InputLine, Negotiation, negotiate, next_line};
use request::{
    ActorId, SessionId, WorkspaceName, parse_request, request_timeout, select_actor,
    select_workspace, validate_launch_options,
};
use session::{
    SessionEntry, SessionRequest, SessionState, Sessions, reap_session, run_session, stop_sessions,
};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};
use tokio::{
    io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
};
use wire::{
    CommandRequest, CommandResponse, ErrorCode, ProtocolLimits, Responses, SESSION_START_TIMEOUT,
    send_response, write_responses,
};

enum ProtocolEnd {
    InputClosed,
    ProtocolError,
    Shutdown,
}

async fn send_request_error(
    responses: &mpsc::Sender<CommandResponse>,
    id: Option<String>,
    session: Option<String>,
    code: ErrorCode,
    message: impl Into<String>,
) -> io::Result<()> {
    send_response(
        responses,
        CommandResponse::request_error(id, session, code, message),
    )
    .await
}

struct OpenRequest {
    id: String,
    session: String,
    actor: String,
    workspace: String,
    command: Vec<String>,
    env: BTreeMap<String, String>,
    read_only: Vec<String>,
    llm_proxy: bool,
}

async fn handle_open<F>(
    req: OpenRequest,
    workspace_root: &Path,
    actor_root: &Path,
    command_factory: &F,
    limits: ProtocolLimits,
    responses: &mpsc::Sender<CommandResponse>,
    sessions: &mut Sessions,
) -> io::Result<()>
where
    F: Fn(&Path, &Path, &LaunchOptions) -> io::Result<Command>,
{
    let OpenRequest {
        id,
        session,
        actor,
        workspace,
        command,
        env,
        read_only,
        llm_proxy,
    } = req;
    let session = match SessionId::parse(&session) {
        Ok(session) => session,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session),
                ErrorCode::InvalidRequest,
                error,
            )
            .await;
        }
    };
    let actor = match ActorId::parse(&actor) {
        Ok(actor) => actor,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session.0),
                ErrorCode::InvalidRequest,
                error,
            )
            .await;
        }
    };
    let workspace = match WorkspaceName::parse(&workspace) {
        Ok(workspace) => workspace,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session.0),
                ErrorCode::InvalidRequest,
                error,
            )
            .await;
        }
    };
    if sessions.entries.contains_key(&session) {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::SessionAlreadyOpen,
            "session is already open",
        )
        .await;
    }
    let workspace = match select_workspace(workspace_root, &workspace) {
        Ok(workspace) => workspace,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session.0),
                ErrorCode::WorkspaceUnavailable,
                error,
            )
            .await;
        }
    };
    let actor = match select_actor(actor_root, &actor) {
        Ok(actor) => actor,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session.0),
                ErrorCode::ActorUnavailable,
                error,
            )
            .await;
        }
    };
    if sessions.entries.len() >= limits.max_sessions {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::CapacityExceeded,
            "maximum open sessions reached",
        )
        .await;
    }
    if let Err(error) = validate_launch_options(&command, &env, &read_only) {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::InvalidRequest,
            error,
        )
        .await;
    }
    let options = LaunchOptions {
        command,
        env,
        read_only,
        llm_proxy,
    };
    let mode = if options.is_direct_pty() {
        ShellMode::DirectPty
    } else {
        ShellMode::Bash
    };
    let command = match command_factory(&workspace, &actor, &options) {
        Ok(command) => command,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session.0),
                ErrorCode::SandboxStartFailed,
                error.to_string(),
            )
            .await;
        }
    };
    let mut shell = match PersistentShell::spawn_with_mode(command, mode).await {
        Ok(shell) => shell,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session.0),
                ErrorCode::SandboxStartFailed,
                error.to_string(),
            )
            .await;
        }
    };
    if mode == ShellMode::Bash
        && let Err(error) = shell.execute(":", SESSION_START_TIMEOUT).await
    {
        let _shutdown = shell.shutdown().await;
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::SandboxStartFailed,
            format!("sandbox failed to start: {error}"),
        )
        .await;
    }
    let (requests, request_receiver) = mpsc::channel(limits.session_queue_capacity + 1);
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
            requests,
            abort: Some(abort),
            task,
            state: SessionState::Active,
        },
    );
    send_response(responses, CommandResponse::opened(id, &session)).await
}

async fn handle_exec(
    id: String,
    session: String,
    command: String,
    timeout_ms: Option<u64>,
    generation: u64,
    responses: &mpsc::Sender<CommandResponse>,
    sessions: &Sessions,
) -> io::Result<()> {
    let session = match SessionId::parse(&session) {
        Ok(session) => session,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session),
                ErrorCode::InvalidRequest,
                error,
            )
            .await;
        }
    };
    let deadline = match request_timeout(timeout_ms) {
        Ok(deadline) => deadline,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session.0),
                ErrorCode::InvalidRequest,
                error,
            )
            .await;
        }
    };
    let Some(entry) = sessions.entries.get(&session) else {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::SessionNotOpen,
            "session is not open",
        )
        .await;
    };
    if !matches!(entry.state, SessionState::Active) {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::SessionClosing,
            "session is closing",
        )
        .await;
    }
    if entry.requests.capacity() <= 1 {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::CapacityExceeded,
            "session command queue is full",
        )
        .await;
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
        })
}

async fn handle_close(
    id: String,
    session: String,
    responses: &mpsc::Sender<CommandResponse>,
    sessions: &mut Sessions,
) -> io::Result<()> {
    let session = match SessionId::parse(&session) {
        Ok(session) => session,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session),
                ErrorCode::InvalidRequest,
                error,
            )
            .await;
        }
    };
    let Some(entry) = sessions.entries.get_mut(&session) else {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::SessionNotOpen,
            "session is not open",
        )
        .await;
    };
    if !matches!(entry.state, SessionState::Active) {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::SessionClosing,
            "session is already closing",
        )
        .await;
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
    Ok(())
}

async fn handle_abort(
    id: String,
    session: String,
    responses: &mpsc::Sender<CommandResponse>,
    sessions: &mut Sessions,
) -> io::Result<()> {
    let session = match SessionId::parse(&session) {
        Ok(session) => session,
        Err(error) => {
            return send_request_error(
                responses,
                Some(id),
                Some(session),
                ErrorCode::InvalidRequest,
                error,
            )
            .await;
        }
    };
    let Some(entry) = sessions.entries.get_mut(&session) else {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::SessionNotOpen,
            "session is not open",
        )
        .await;
    };
    if !matches!(entry.state, SessionState::Active) {
        return send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::SessionClosing,
            "session is already closing",
        )
        .await;
    }
    let Some(abort) = entry.abort.take() else {
        send_request_error(
            responses,
            Some(id),
            Some(session.0),
            ErrorCode::Internal,
            "session abort channel is unavailable",
        )
        .await?;
        return Err(io::Error::other("active session has no abort sender"));
    };
    match abort.send(()) {
        Ok(()) => {
            entry.state = SessionState::Aborting { id };
            Ok(())
        }
        Err(()) => {
            send_request_error(
                responses,
                Some(id),
                Some(session.0),
                ErrorCode::Internal,
                "session could not be aborted",
            )
            .await?;
            Err(io::Error::other(
                "session worker exited before receiving abort",
            ))
        }
    }
}

struct RequestEnv<'a> {
    workspace_root: &'a Path,
    actor_root: &'a Path,
    llm_proxy: bool,
    limits: ProtocolLimits,
}

async fn run_requests<R, F>(
    input: &mut R,
    env: RequestEnv<'_>,
    command_factory: &F,
    responses: &mpsc::Sender<CommandResponse>,
    sessions: &mut Sessions,
) -> io::Result<ProtocolEnd>
where
    R: AsyncBufRead + Unpin,
    F: Fn(&Path, &Path, &LaunchOptions) -> io::Result<Command>,
{
    let RequestEnv {
        workspace_root,
        actor_root,
        llm_proxy,
        limits,
    } = env;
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
                send_request_error(responses, None, None, ErrorCode::InvalidRequest, error).await?;
                continue;
            }
        };
        let request = match parse_request(&line) {
            Ok(request) => request,
            Err(error) => {
                send_request_error(responses, None, None, ErrorCode::InvalidRequest, error).await?;
                continue;
            }
        };
        match request {
            CommandRequest::Hello { .. } => {
                send_request_error(
                    responses,
                    None,
                    None,
                    ErrorCode::InvalidRequest,
                    "hello can be sent only once",
                )
                .await?;
                return Ok(ProtocolEnd::ProtocolError);
            }
            CommandRequest::Open {
                id,
                session,
                actor,
                workspace,
                command,
                env,
                read_only,
            } => {
                handle_open(
                    OpenRequest {
                        id,
                        session,
                        actor,
                        workspace,
                        command,
                        env,
                        read_only,
                        llm_proxy,
                    },
                    workspace_root,
                    actor_root,
                    command_factory,
                    limits,
                    responses,
                    sessions,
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
                handle_exec(
                    id, session, command, timeout_ms, generation, responses, sessions,
                )
                .await?;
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
                let session = match SessionId::parse(&session) {
                    Ok(session) => session,
                    Err(error) => {
                        send_request_error(
                            responses,
                            Some(id),
                            Some(session),
                            ErrorCode::InvalidRequest,
                            error,
                        )
                        .await?;
                        continue;
                    }
                };
                let Some(entry) = sessions.entries.get(&session) else {
                    send_request_error(
                        responses,
                        Some(id),
                        Some(session.0),
                        ErrorCode::SessionNotOpen,
                        "session is not open",
                    )
                    .await?;
                    continue;
                };
                if !matches!(entry.state, SessionState::Active) {
                    send_request_error(
                        responses,
                        Some(id),
                        Some(session.0),
                        ErrorCode::SessionClosing,
                        "session is closing",
                    )
                    .await?;
                    continue;
                }
                if entry.requests.capacity() <= 1 {
                    send_request_error(
                        responses,
                        Some(id),
                        Some(session.0),
                        ErrorCode::CapacityExceeded,
                        "session command queue is full",
                    )
                    .await?;
                    continue;
                }
                let request = SessionRequest::Terminal {
                    id: id.clone(),
                    action,
                    data,
                    rows,
                    columns,
                    generation,
                };
                if let Err(error) = entry.requests.try_send(request) {
                    send_request_error(
                        responses,
                        Some(id),
                        Some(session.0),
                        ErrorCode::CapacityExceeded,
                        error.to_string(),
                    )
                    .await?;
                }
            }
            CommandRequest::Close { id, session } => {
                handle_close(id, session, responses, sessions).await?;
            }
            CommandRequest::Abort { id, session } => {
                handle_abort(id, session, responses, sessions).await?;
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

async fn run_with_limits<R, W, F, H>(
    input: R,
    output: W,
    workspace_root: PathBuf,
    actor_root: PathBuf,
    command_factory: F,
    limits: ProtocolLimits,
    on_negotiated: H,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
    F: Fn(&Path, &Path, &LaunchOptions) -> io::Result<Command>,
    H: FnOnce(bool) -> io::Result<()>,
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
        Ok(Negotiation::Accepted { llm_proxy }) => match on_negotiated(llm_proxy) {
            Ok(()) => {
                send_response(&responses, CommandResponse::ready(limits)).await?;
                run_requests(
                    &mut input,
                    RequestEnv {
                        workspace_root: &workspace_root,
                        actor_root: &actor_root,
                        llm_proxy,
                        limits,
                    },
                    &command_factory,
                    &responses,
                    &mut sessions,
                )
                .await
            }
            Err(error) => {
                let _ = send_response(
                    &responses,
                    CommandResponse::request_error(
                        None,
                        None,
                        ErrorCode::Internal,
                        format!("guest initialization failed: {error}"),
                    ),
                )
                .await;
                Err(error)
            }
        },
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

#[cfg(target_os = "linux")]
pub(crate) async fn run_with_negotiated_hook<R, W, F, H>(
    input: R,
    output: W,
    workspace_root: PathBuf,
    actor_root: PathBuf,
    command_factory: F,
    on_negotiated: H,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
    F: Fn(&Path, &Path, &LaunchOptions) -> io::Result<Command>,
    H: FnOnce(bool) -> io::Result<()>,
{
    run_with_limits(
        input,
        output,
        workspace_root,
        actor_root,
        command_factory,
        ProtocolLimits::default(),
        on_negotiated,
    )
    .await
}

#[cfg(test)]
mod tests;
