#![warn(missing_docs)]
//! Serves ANSI sessions over the Agent Client Protocol (ACP v1) on stdio.
//!
//! Editors and terminal UIs (Zed, Toad, JetBrains, Neovim) spawn `ansi acp`
//! and exchange newline-delimited JSON-RPC 2.0 messages on stdin and stdout.
//! Every session still runs through ANSI's 9P runtime and durable journal, so
//! a session opened from an ACP client is inspectable and attachable from the
//! CLI (including `ansi attach --shell`) and vice versa.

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

use ansi_host::{
    InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext, Projection, RootClient,
};
use ansi_interpreter::{InterpreterRequest, SessionHost, StepBudget};
use serde_json::{Value, json};

use protocol::{
    AcpSessionInfo, CancelParams, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND,
    IncomingMessage, InitializeParams, ListSessionsParams, LoadSessionParams, NewSessionParams,
    PromptParams, TurnTranslator, error_response, extract_prompt_text, initialize_result,
    ok_response, parse_message, session_update,
};

/// Resolves or starts the durable runtime socket that backs ACP sessions.
pub trait RuntimeConnector {
    /// Returns the socket path of an already-running runtime for `database`, if any.
    ///
    /// # Errors
    ///
    /// Returns a diagnostic string when runtime metadata cannot be read.
    fn served_socket(&self, database: &Path) -> Result<Option<PathBuf>, String>;

    /// Ensures a durable runtime is serving `workspace` and `database` and returns its socket.
    ///
    /// # Errors
    ///
    /// Returns a diagnostic string when the runtime cannot be started.
    fn ensure_runtime(&self, workspace: &Path, database: &Path) -> Result<PathBuf, String>;
}

/// Configuration for running an ACP v1 stdio server.
pub struct AcpConfig {
    /// Default workspace directory when a client omits `cwd`.
    pub default_workspace: PathBuf,
    /// Durable SQLite database path (ignored when `ephemeral` is `true`).
    pub database: PathBuf,
    /// When `true`, isolate sessions in a temporary directory deleted on shutdown.
    pub ephemeral: bool,
    /// Default agent selection for newly created ACP sessions.
    pub agent: InteractiveAgent,
    /// Optional explicit model profile override for new ACP sessions.
    pub model: Option<ansi_manifest::ModelSpec>,
    /// Maximum model calls per turn.
    pub step_budget: StepBudget,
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
pub fn serve_stdio(config: AcpConfig, connector: &dyn RuntimeConnector) -> Result<(), AcpError> {
    let (database, ephemeral_guard) = if config.ephemeral {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("ansi.sqlite");
        (path, Some(dir))
    } else {
        (config.database, None)
    };

    let cancellations: CancellationMap = Arc::new(Mutex::new(BTreeMap::new()));
    let (tx, rx) = mpsc::channel::<ReaderEvent>();
    let reader_cancellations = Arc::clone(&cancellations);
    let reader_thread = thread::Builder::new()
        .name("ansi-acp-stdin".to_owned())
        .spawn(move || read_stdin_loop(tx, reader_cancellations))?;

    let mut server = AcpServer {
        default_workspace: config.default_workspace,
        database,
        ephemeral: config.ephemeral,
        ephemeral_socket: None,
        _ephemeral_guard: ephemeral_guard,
        agent: config.agent,
        model: config.model,
        step_budget: config.step_budget,
        connector,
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
    server.shutdown();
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

struct AcpServer<'a> {
    default_workspace: PathBuf,
    database: PathBuf,
    ephemeral: bool,
    ephemeral_socket: Option<PathBuf>,
    _ephemeral_guard: Option<tempfile::TempDir>,
    agent: InteractiveAgent,
    model: Option<ansi_manifest::ModelSpec>,
    step_budget: StepBudget,
    connector: &'a dyn RuntimeConnector,
    sessions: BTreeMap<String, InteractiveHost>,
    cancellations: CancellationMap,
}

impl AcpServer<'_> {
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
        let workspace = match self.resolve_cwd(params.cwd.as_deref()) {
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
        let workspace = match self.resolve_cwd(params.cwd.as_deref()) {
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
            Some(cwd) => match std::fs::canonicalize(cwd) {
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
        let Some(host) = self.sessions.get_mut(&session_id) else {
            return Ok(error_response(
                Some(id),
                ERR_INVALID_PARAMS,
                format!("unknown session `{session_id}`; call session/new or session/load first"),
            ));
        };
        host.cancellation_flag().store(false, Ordering::SeqCst);
        let mut translator = TurnTranslator::default();
        let mut write_failure: Option<AcpError> = None;
        let result = host.submit(InterpreterRequest::Text(prompt), &mut |event| {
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

    fn resolve_cwd(&self, cwd: Option<&str>) -> Result<PathBuf, String> {
        let candidate = match cwd {
            Some(path) => PathBuf::from(path),
            None => self.default_workspace.clone(),
        };
        require_directory(&candidate)?;
        std::fs::canonicalize(&candidate)
            .map_err(|error| format!("cannot resolve cwd `{}`: {error}", candidate.display()))
    }

    fn open_session(
        &mut self,
        workspace: &Path,
        resume: Option<String>,
    ) -> Result<String, AcpError> {
        let mut host = if let Some(selector) = resume {
            let socket = if self.ephemeral {
                self.ephemeral_socket
                    .clone()
                    .or_else(|| self.connector.served_socket(&self.database).ok().flatten())
                    .ok_or_else(|| {
                        AcpError::Session(format!("session `{selector}` is not available"))
                    })?
            } else {
                match self
                    .connector
                    .served_socket(&self.database)
                    .map_err(AcpError::Session)?
                {
                    Some(socket) => socket,
                    None => self
                        .connector
                        .ensure_runtime(workspace, &self.database)
                        .map_err(AcpError::Session)?,
                }
            };
            InteractiveHost::connect_session(&socket, &selector).map_err(session_err)?
        } else {
            let config = InteractiveConfig {
                workspace: workspace.to_path_buf(),
                database: self.database.clone(),
                agent: self.agent.clone(),
                model: self.model.clone(),
                session: None,
                name: None,
                step_budget: self.step_budget,
            };
            if self.ephemeral {
                if let Some(socket) = self
                    .ephemeral_socket
                    .clone()
                    .or_else(|| self.connector.served_socket(&self.database).ok().flatten())
                {
                    InteractiveHost::attach(config, &socket).map_err(session_err)?
                } else {
                    let host = InteractiveHost::open(config).map_err(session_err)?;
                    self.ephemeral_socket = Some(host.socket().to_path_buf());
                    host
                }
            } else {
                let socket = match self
                    .connector
                    .served_socket(&self.database)
                    .map_err(AcpError::Session)?
                {
                    Some(socket) => socket,
                    None => self
                        .connector
                        .ensure_runtime(workspace, &self.database)
                        .map_err(AcpError::Session)?,
                };
                InteractiveHost::attach(config, &socket).map_err(session_err)?
            }
        };
        host.configure_invocation(
            InvocationContext::Standalone {
                cwd: workspace.to_path_buf(),
            },
            None,
        )
        .map_err(session_err)?;
        let session_id = host.session_name().to_owned();
        if let Ok(mut flags) = self.cancellations.lock() {
            flags.insert(session_id.clone(), host.cancellation_flag());
        }
        self.sessions.insert(session_id.clone(), host);
        Ok(session_id)
    }

    fn replay_session_history(&self, session_id: &str) -> Result<Vec<Value>, AcpError> {
        let Some(host) = self.sessions.get(session_id) else {
            return Err(AcpError::Session(format!(
                "session `{session_id}` is not loaded"
            )));
        };
        let journal = host.observer_journal().map_err(session_err)?;
        let projection = Projection::new(journal.as_ref());
        let turns = projection.turns(session_id).map_err(session_err)?;
        let mut translator = TurnTranslator::default();
        let mut updates = Vec::new();
        for (index, item) in turns.iter().enumerate() {
            let number = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
            let inspection = projection
                .turn_inspection_for_item(item, number)
                .map_err(session_err)?;
            updates.extend(translator.replay_turn(&inspection));
        }
        Ok(updates)
    }

    fn list_sessions(&self, cwd_filter: Option<&Path>) -> Result<Vec<AcpSessionInfo>, AcpError> {
        let socket = self.ephemeral_socket.clone().or(self
            .connector
            .served_socket(&self.database)
            .map_err(AcpError::Session)?);
        let entries = if let Some(socket) = socket {
            let root = RootClient::attach(&socket).map_err(session_err)?;
            root.session_index().map_err(session_err)?
        } else {
            Vec::new()
        };
        let mut results = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for entry in entries {
            let workspace = entry
                .workspace
                .as_deref()
                .map(|path| path.to_path_buf())
                .unwrap_or_else(|| self.default_workspace.clone());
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
        for (session_id, host) in &self.sessions {
            if seen.contains(session_id) {
                continue;
            }
            if let Some(filter) = cwd_filter
                && host.workspace() != filter
            {
                continue;
            }
            results.push(AcpSessionInfo {
                session_id: session_id.clone(),
                cwd: host.workspace().display().to_string(),
                title: None,
            });
        }
        Ok(results)
    }

    fn shutdown(&mut self) {
        // Dropping attached hosts disconnects from a shared runtime without
        // stopping it, while dropping any in-process ephemeral LocalServer.
        self.sessions.clear();
    }
}

fn require_directory(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(format!(
            "workspace path is not a directory: {}",
            path.display()
        )),
        Err(error) => Err(format!(
            "could not resolve workspace {}: {error}",
            path.display()
        )),
    }
}

fn session_err(error: impl fmt::Display) -> AcpError {
    AcpError::Session(error.to_string())
}

fn write_json_line(writer: &mut impl Write, value: &Value) -> Result<(), AcpError> {
    serde_json::to_writer(&mut *writer, value)
        .map_err(|error| AcpError::Io(io::Error::other(error)))?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
