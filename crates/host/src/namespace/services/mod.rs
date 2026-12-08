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
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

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
        }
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
