#![warn(missing_docs)]
//! Serves ANSI sessions over the Agent Client Protocol (ACP v1) on stdio.
//!
//! Editors and terminal UIs (Zed, Toad, JetBrains, Neovim) spawn `ansi acp`
//! and exchange newline-delimited JSON-RPC 2.0 messages on stdin and stdout.
//! Every session still runs through ANSI's 9P runtime and durable journal, so
//! a session opened from an ACP client is inspectable and attachable from the
//! CLI (including `ansi attach --shell`) and vice versa.

mod args;
pub use args::AcpArgs;
mod protocol;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use ansi_interpreter::{InterpreterEvent, TurnInspection};
use ansi_protocol::SessionIndexEntry;
mod remote;
pub use remote::{serve_local, serve_remote};
use serde_json::{Value, json};

use protocol::{
    AcpSessionInfo, CancelParams, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND,
    IncomingMessage, InitializeParams, ListSessionsParams, LoadSessionParams, NewSessionParams,
    PromptParams, TurnTranslator, error_response, extract_prompt_text, initialize_result,
    ok_response, parse_message, session_update,
};

/// Supplies sessions to the ACP wire adapter without coupling it to a store.
pub trait SessionBackend {
    /// Resolves editor metadata under the selected workspace policy.
    fn resolve_cwd(&self, cwd: Option<&str>) -> Result<PathBuf, String>;
    /// Opens a new session or resumes a selector and returns its interrupt flag.
    fn open_session(
        &mut self,
        workspace: &Path,
        resume: Option<String>,
    ) -> Result<(String, Arc<AtomicBool>), AcpError>;
    /// Returns the transcript for a loaded session.
    fn history(&self, id: &str) -> Result<Vec<TurnInspection>, AcpError>;
    /// Lists the runtime's retained sessions.
    fn sessions(&self) -> Result<Vec<SessionIndexEntry>, AcpError>;
    /// Submits a prompt and emits interpreter events until the turn ends.
    fn submit(
        &mut self,
        id: &str,
        prompt: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), AcpError>;
}

/// Failures reported while running the ACP stdio server.
#[derive(Debug)]
pub enum AcpError {
    /// Stdout closed while streaming a response or update.
    BrokenPipe,
    /// Terminal or JSON framing I/O failure.
    Io(io::Error),
    /// Host or session-layer failure.
    Session(String),
}

impl fmt::Display for AcpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BrokenPipe => formatter.write_str("downstream pipe closed"),
            Self::Io(error) => write!(formatter, "I/O failed: {error}"),
            Self::Session(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for AcpError {}

impl From<io::Error> for AcpError {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::BrokenPipe {
            Self::BrokenPipe
        } else {
            Self::Io(error)
        }
    }
}

enum ReaderEvent {
    Message(IncomingMessage),
    ProtocolError {
        id: Option<Value>,
        code: i64,
        message: String,
    },
    Eof,
}

type CancellationMap = Arc<Mutex<BTreeMap<String, Arc<AtomicBool>>>>;

/// Runs the ACP JSON-RPC 2.0 server on stdio until stdin closes.
///
/// # Errors
///
/// Returns [`AcpError`] on stdio framing failures or unrecoverable startup errors.
pub fn serve_stdio(backend: impl SessionBackend) -> Result<(), AcpError> {
    let cancellations: CancellationMap = Arc::new(Mutex::new(BTreeMap::new()));
    let (tx, rx) = mpsc::channel::<ReaderEvent>();
    let reader_cancellations = Arc::clone(&cancellations);
    let reader_thread = thread::Builder::new()
        .name("ansi-acp-stdin".to_owned())
        .spawn(move || read_stdin_loop(tx, reader_cancellations))?;

    let mut server = AcpServer {
        backend,
        sessions: BTreeMap::new(),
        cancellations,
    };
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    for event in rx {
        match event {
            ReaderEvent::Eof => break,
            ReaderEvent::ProtocolError { id, code, message } => {
                write_json_line(&mut writer, &error_response(id, code, message))?;
            }
            ReaderEvent::Message(message) => {
                server.handle_message(message, &mut writer)?;
            }
        }
    }
    drop(server);
    drop(reader_thread);
    Ok(())
}

fn read_stdin_loop(tx: mpsc::Sender<ReaderEvent>, cancellations: CancellationMap) {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                let _sent = tx.send(ReaderEvent::Eof);
                break;
            }
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match parse_message(trimmed) {
                    Ok(message) => {
                        if message.method == "session/cancel" && message.id.is_none() {
                            if let Ok(params) =
                                serde_json::from_value::<CancelParams>(message.params)
                                && let Ok(flags) = cancellations.lock()
                                && let Some(flag) = flags.get(&params.session_id)
                            {
                                flag.store(true, Ordering::SeqCst);
                            }
                            continue;
                        }
                        if tx.send(ReaderEvent::Message(message)).is_err() {
                            break;
                        }
                    }
                    Err((id, code, message)) => {
                        if tx
                            .send(ReaderEvent::ProtocolError { id, code, message })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Err(_) => {
                let _sent = tx.send(ReaderEvent::Eof);
                break;
            }
        }
    }
}

struct AcpServer<B> {
    backend: B,
    sessions: BTreeMap<String, (PathBuf, Arc<AtomicBool>)>,
    cancellations: CancellationMap,
}
impl<B: SessionBackend> AcpServer<B> {
    fn handle_message(
        &mut self,
        message: IncomingMessage,
        writer: &mut impl Write,
    ) -> Result<(), AcpError> {
        // Ignore unknown notifications (no `id`) per JSON-RPC 2.0.
        let Some(id) = message.id else {
            return Ok(());
        };
        let response = match message.method.as_str() {
            "initialize" => self.handle_initialize(id, message.params),
            "authenticate" => ok_response(id, json!({})),
            "session/new" => self.handle_session_new(id, message.params),
            "session/load" => self.handle_session_load(id, message.params, writer)?,
            "session/list" => self.handle_session_list(id, message.params),
            "session/prompt" => self.handle_session_prompt(id, message.params, writer)?,
            other => error_response(
                Some(id),
                ERR_METHOD_NOT_FOUND,
                format!("unsupported ACP method `{other}`"),
            ),
        };
        write_json_line(writer, &response)
    }

    fn handle_initialize(&mut self, id: Value, params: Value) -> Value {
        let params: InitializeParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => {
                return error_response(
                    Some(id),
                    ERR_INVALID_PARAMS,
                    format!("invalid initialize params: {error}"),
                );
            }
        };
        match initialize_result(&params) {
            Ok(result) => ok_response(id, result),
            Err(message) => error_response(Some(id), ERR_INVALID_PARAMS, message),
        }
    }

    fn handle_session_new(&mut self, id: Value, params: Value) -> Value {
        let params: NewSessionParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => {
                return error_response(
                    Some(id),
                    ERR_INVALID_PARAMS,
                    format!("invalid session/new params: {error}"),
                );
            }
        };
        let workspace = match self.backend.resolve_cwd(params.cwd.as_deref()) {
            Ok(workspace) => workspace,
            Err(message) => return error_response(Some(id), ERR_INVALID_PARAMS, message),
        };
        match self.open_session(&workspace, None) {
            Ok(session_id) => ok_response(id, json!({ "sessionId": session_id })),
            Err(error) => error_response(Some(id), ERR_INTERNAL, error.to_string()),
        }
    }

    fn handle_session_load(
        &mut self,
        id: Value,
        params: Value,
        writer: &mut impl Write,
    ) -> Result<Value, AcpError> {
        let params: LoadSessionParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => {
                return Ok(error_response(
                    Some(id),
                    ERR_INVALID_PARAMS,
                    format!("invalid session/load params: {error}"),
                ));
            }
        };
        let workspace = match self.backend.resolve_cwd(params.cwd.as_deref()) {
            Ok(workspace) => workspace,
            Err(message) => return Ok(error_response(Some(id), ERR_INVALID_PARAMS, message)),
        };
        let session_id = if self.sessions.contains_key(&params.session_id) {
            params.session_id
        } else {
            match self.open_session(&workspace, Some(params.session_id)) {
                Ok(session_id) => session_id,
                Err(error) => {
                    return Ok(error_response(Some(id), ERR_INTERNAL, error.to_string()));
                }
            }
        };
        let replay = self.replay_session_history(&session_id);
        match replay {
            Ok(updates) => {
                for update in updates {
                    write_json_line(writer, &session_update(&session_id, update))?;
                }
                Ok(ok_response(id, json!({})))
            }
            Err(error) => Ok(error_response(Some(id), ERR_INTERNAL, error.to_string())),
        }
    }

    fn handle_session_list(&self, id: Value, params: Value) -> Value {
        let params: ListSessionsParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => {
                return error_response(
                    Some(id),
                    ERR_INVALID_PARAMS,
                    format!("invalid session/list params: {error}"),
                );
            }
        };
        let cwd_filter = match params.cwd.as_deref() {
            Some(cwd) => match self.backend.resolve_cwd(Some(cwd)) {
                Ok(path) => Some(path),
                Err(error) => {
                    return error_response(
                        Some(id),
                        ERR_INVALID_PARAMS,
                        format!("invalid cwd `{cwd}`: {error}"),
                    );
                }
            },
            None => None,
        };
        match self.list_sessions(cwd_filter.as_deref()) {
            Ok(sessions) => ok_response(id, json!({ "sessions": sessions })),
            Err(error) => error_response(Some(id), ERR_INTERNAL, error.to_string()),
        }
    }

    fn handle_session_prompt(
        &mut self,
        id: Value,
        params: Value,
        writer: &mut impl Write,
    ) -> Result<Value, AcpError> {
        let params: PromptParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => {
                return Ok(error_response(
                    Some(id),
                    ERR_INVALID_PARAMS,
                    format!("invalid session/prompt params: {error}"),
                ));
            }
        };
        let prompt = match extract_prompt_text(&params.prompt) {
            Ok(prompt) => prompt,
            Err(message) => return Ok(error_response(Some(id), ERR_INVALID_PARAMS, message)),
        };
        let session_id = params.session_id;
        let Some((_, flag)) = self.sessions.get(&session_id) else {
            return Ok(error_response(
                Some(id),
                ERR_INVALID_PARAMS,
                format!("unknown session `{session_id}`; call session/new or session/load first"),
            ));
        };
        flag.store(false, Ordering::SeqCst);
        let mut translator = TurnTranslator::default();
        let mut write_failure: Option<AcpError> = None;
        let result = self.backend.submit(&session_id, prompt, &mut |event| {
            if write_failure.is_some() {
                return;
            }
            for update in translator.translate(&event) {
                if let Err(error) = write_json_line(writer, &session_update(&session_id, update)) {
                    write_failure = Some(error);
                    break;
                }
            }
        });
        if let Some(error) = write_failure {
            return Err(error);
        }
        match result {
            Ok(_) => match translator.stop_reason() {
                Ok(reason) => Ok(ok_response(id, json!({ "stopReason": reason }))),
                Err(message) => Ok(error_response(Some(id), ERR_INTERNAL, message)),
            },
            Err(error) => Ok(error_response(Some(id), ERR_INTERNAL, error.to_string())),
        }
    }

    fn open_session(
        &mut self,
        workspace: &Path,
        resume: Option<String>,
    ) -> Result<String, AcpError> {
        let (id, flag) = self.backend.open_session(workspace, resume)?;
        if let Ok(mut flags) = self.cancellations.lock() {
            flags.insert(id.clone(), flag.clone());
        }
        self.sessions
            .insert(id.clone(), (workspace.to_owned(), flag));
        Ok(id)
    }
    fn replay_session_history(&self, session_id: &str) -> Result<Vec<Value>, AcpError> {
        let mut translator = TurnTranslator::default();
        let mut updates = Vec::new();
        for inspection in self.backend.history(session_id)? {
            updates.extend(translator.replay_turn(&inspection));
        }
        Ok(updates)
    }
    fn list_sessions(&self, cwd_filter: Option<&Path>) -> Result<Vec<AcpSessionInfo>, AcpError> {
        let entries = self.backend.sessions()?;
        let mut results = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for entry in entries {
            let workspace = entry
                .workspace
                .as_deref()
                .map(|path| path.to_path_buf())
                .unwrap_or(self.backend.resolve_cwd(None).map_err(AcpError::Session)?);
            if let Some(filter) = cwd_filter
                && workspace.as_path() != filter
            {
                continue;
            }
            seen.insert(entry.id.clone());
            let title = entry.name.or(entry.preview);
            results.push(AcpSessionInfo {
                session_id: entry.id,
                cwd: workspace.display().to_string(),
                title,
            });
        }
        // Include newly opened sessions that have not submitted a turn yet.
        for (session_id, (workspace, _)) in &self.sessions {
            if seen.contains(session_id) {
                continue;
            }
            if let Some(filter) = cwd_filter
                && workspace != filter
            {
                continue;
            }
            results.push(AcpSessionInfo {
                session_id: session_id.clone(),
                cwd: workspace.display().to_string(),
                title: None,
            });
        }
        Ok(results)
    }
}
fn write_json_line(writer: &mut impl Write, value: &Value) -> Result<(), AcpError> {
    serde_json::to_writer(&mut *writer, value)
        .map_err(|error| AcpError::Io(io::Error::other(error)))?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
