//! The guest executor's request loop: it reads requests from the host,
//! opens and routes sessions, and shuts them all down when input ends, so the
//! host can drive many sandboxed shells over one stream.

mod input;
mod request;
mod session;
mod wire;

use crate::shell::PersistentShell;
use input::{InputLine, Negotiation, negotiate, next_line};
use request::{
    ActorId, SessionId, WorkspaceName, parse_request, request_timeout, select_actor,
    select_workspace,
};
use session::{
    SessionEntry, SessionRequest, SessionState, Sessions, reap_session, run_session, stop_sessions,
};
use std::{
    io,
    path::{Path, PathBuf},
};
use tokio::{
    io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
};
use wire::{
    CommandRequest, CommandResponse, ErrorCode, ProtocolLimits, ResponseKind, Responses,
    SESSION_START_TIMEOUT, send_response, write_responses,
};

enum ProtocolEnd {
    InputClosed,
    ProtocolError,
    Shutdown,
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
mod tests;
