//! The per-session worker: one task per open session owns its shell, runs
//! queued commands in order, and answers abort and close, so a slow command
//! in one session never blocks the request loop or another session.

use crate::shell::{PersistentShell, ShellOutput};
use std::{collections::HashMap, io, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use super::{
    combine,
    request::SessionId,
    wire::{CommandResponse, ErrorCode, ResponseKind, Responses, TerminalAction, send_response},
};

pub(super) enum SessionRequest {
    Execute {
        id: String,
        command: String,
        deadline: Duration,
        generation: u64,
    },
    Terminal {
        id: String,
        action: TerminalAction,
        data: Vec<u8>,
        rows: u16,
        columns: u16,
        generation: u64,
    },
    Close {
        id: Option<String>,
    },
}

pub(super) enum SessionState {
    Active,
    Closing,
    Aborting { id: String },
}

pub(super) struct SessionEntry {
    pub(super) requests: mpsc::Sender<SessionRequest>,
    pub(super) abort: Option<oneshot::Sender<()>>,
    pub(super) task: JoinHandle<io::Result<()>>,
    pub(super) state: SessionState,
}

pub(super) struct Sessions {
    pub(super) entries: HashMap<SessionId, SessionEntry>,
    pub(super) completion_sender: mpsc::UnboundedSender<SessionId>,
    pub(super) completions: mpsc::UnboundedReceiver<SessionId>,
}

impl Sessions {
    pub(super) fn new() -> Self {
        let (completion_sender, completions) = mpsc::unbounded_channel();
        Self {
            entries: HashMap::new(),
            completion_sender,
            completions,
        }
    }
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

pub(super) async fn run_session(
    session: SessionId,
    mut shell: PersistentShell,
    mut requests: mpsc::Receiver<SessionRequest>,
    mut abort: oneshot::Receiver<()>,
    responses: mpsc::Sender<CommandResponse>,
) -> io::Result<()> {
    let mut terminal_error: Option<io::Error> = None;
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
                if shell.is_direct_pty() {
                    send_response(
                        &responses,
                        CommandResponse::request_error(
                            Some(id),
                            Some(session.0.clone()),
                            ErrorCode::InvalidRequest,
                            "direct PTY sessions do not accept exec commands",
                        ),
                    )
                    .await?;
                    continue;
                }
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
                    Some(error) => CommandResponse::execution_error(id, &session, error),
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
                                let response =
                                    CommandResponse::execution_error(id, &session, &error);
                                terminal_error = Some(error);
                                response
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
                let response = match shell.terminal(action.as_str(), &data, rows, columns).await {
                    Ok(output) => {
                        if action == TerminalAction::Attach {
                            attached = true;
                        }
                        if action == TerminalAction::Detach && output.exit_code == 0 {
                            attached = false;
                        }
                        CommandResponse::execution(id, &session, output)
                    }
                    Err(error) => CommandResponse::execution_error(id, &session, &error),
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
        let response = CommandResponse::execution_lost(id, &session, "session aborted");
        if let Err(error) = send_response(&responses, response).await {
            operation = Err(error);
            break;
        }
    }
    combine(operation, cleanup)
}

async fn finish_session(
    session: SessionId,
    entry: SessionEntry,
    responses: &mpsc::Sender<CommandResponse>,
) -> io::Result<()> {
    let SessionEntry {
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

pub(super) async fn reap_session(
    sessions: &mut HashMap<SessionId, SessionEntry>,
    session: &SessionId,
    responses: &mpsc::Sender<CommandResponse>,
) -> io::Result<()> {
    let Some(entry) = sessions.remove(session) else {
        return Err(io::Error::other("completed session was not registered"));
    };
    finish_session(session.clone(), entry, responses).await
}

pub(super) async fn stop_sessions(
    sessions: &mut HashMap<SessionId, SessionEntry>,
    responses: &mpsc::Sender<CommandResponse>,
) -> io::Result<()> {
    let mut entries = Vec::new();
    let mut first_error = None;
    for (session, entry) in sessions.drain() {
        let SessionEntry {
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
