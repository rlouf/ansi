//! Mounted operations and durable invocation context.

pub(crate) mod agent_mounts;
pub(crate) mod bins;
pub(crate) mod context;
pub(crate) mod events;
pub(crate) mod mailbox;
pub mod mcp;
pub(crate) mod namespace;
pub(crate) mod skills;
mod tests;
pub(crate) mod web;

use std::io;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};

pub use crate::broker::ActionBroker;
use crate::runtime::AgentEventSink;
pub use web::WebSearchConfig;

/// Identifies a tool invocation's conversation and durable store.
#[derive(Clone)]
pub struct Context {
    pub(crate) session: String,
    pub(crate) run: String,
    pub(crate) database: PathBuf,
    pub(crate) sink: Option<AgentEventSink>,
    pub(crate) readers: Option<Arc<crate::journal_read::SharedReaders>>,
    pub(crate) caller: Option<crate::mcp::client::Caller>,
    /// Where one invocation's operation leaves the policy decision that the
    /// broker journals with its outcome.
    pub(crate) decision: Option<Arc<Mutex<Option<Value>>>>,
}

impl Context {
    /// Creates context for calls recorded directly in the durable store.
    #[must_use]
    pub fn new(session: String, run: String, database: PathBuf) -> Self {
        Self {
            session,
            run,
            database,
            sink: None,
            readers: None,
            caller: None,
            decision: None,
        }
    }

    pub(crate) fn with_runtime(
        session: String,
        run: String,
        database: PathBuf,
        sink: Option<AgentEventSink>,
        readers: Arc<crate::journal_read::SharedReaders>,
    ) -> Self {
        Self {
            session,
            run,
            database,
            sink,
            readers: Some(readers),
            caller: None,
            decision: None,
        }
    }

    /// Names who calls the session's tools: the declared agent (none for a
    /// person), the project revision, and the root of the delegation tree
    /// (the session itself when absent). MCP tools send it to their server
    /// as `_meta.ansi`; without it they name the session alone.
    #[must_use]
    pub fn with_caller(
        mut self,
        agent: Option<String>,
        revision_id: Option<String>,
        root_session: Option<String>,
    ) -> Self {
        self.caller = Some(crate::mcp::client::Caller {
            session_id: self.session.clone(),
            agent,
            revision_id,
            root_session_id: root_session.unwrap_or_else(|| self.session.clone()),
        });
        self
    }

    /// Gives one invocation its own place for a policy decision. The
    /// context is otherwise shared by every invocation of a session.
    pub(crate) fn for_invocation(mut self) -> Self {
        self.decision = Some(Arc::default());
        self
    }

    /// Leaves the policy decision of this invocation for the journal.
    pub(crate) fn note_decision(&self, decision: Value) {
        if let Some(slot) = &self.decision {
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(decision);
        }
    }

    /// Takes the policy decision of this invocation, if one was made.
    pub(crate) fn take_decision(&self) -> Option<Value> {
        self.decision
            .as_ref()?
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// The caller the session's tools are called for: the one named with
    /// [`Context::with_caller`], or just the session.
    pub(crate) fn caller(&self) -> crate::mcp::client::Caller {
        self.caller
            .clone()
            .unwrap_or_else(|| crate::mcp::client::Caller {
                session_id: self.session.clone(),
                agent: None,
                revision_id: None,
                root_session_id: self.session.clone(),
            })
    }
}

/// Defines execution independently of filesystem transport and invocation persistence.
pub trait Operation: Send + Sync {
    /// Returns operation discovery text (the first non-empty line is used as
    /// the short summary in `ActionSpec::description`).
    fn help(&self) -> String;
    /// Returns the JSON input schema.
    fn schema(&self) -> Value;
    /// Checks domain-specific input invariants after JSON Schema validation.
    ///
    /// # Errors
    /// Returns an error for locally invalid input.
    fn validate(&self, input: &Value) -> io::Result<()>;
    /// Executes on a dedicated worker after durable admission.
    ///
    /// # Errors
    /// Returns an error when execution cannot produce an outcome.
    fn execute(&self, input: Value, cancellation: Arc<AtomicBool>) -> io::Result<Outcome>;
    /// Executes for the session `ctx` is bound to. Operations that tell a
    /// remote service who is calling override this; the rest ignore `ctx`.
    ///
    /// # Errors
    /// As [`Operation::execute`].
    fn execute_for(
        &self,
        ctx: &Context,
        input: Value,
        cancellation: Arc<AtomicBool>,
    ) -> io::Result<Outcome> {
        let _ = ctx;
        self.execute(input, cancellation)
    }
}

/// Carries retained output and the invocation terminal state.
pub enum Outcome {
    /// Contains successful output.
    Succeeded(Value),
    /// Contains service error output.
    Failed(Value),
    /// Contains cancellation output.
    Cancelled(Value),
}

pub(crate) fn failure(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": {"code": code, "message": message}})
}

pub(crate) fn poison(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}
