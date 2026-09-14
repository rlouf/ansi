//! Host-owned service admission and observable invocation state.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::watch;

/// Admits keyed requests using the authority supplied by the mounting host.
///
/// Services own execution and persistence. Opening a file never calls a service.
pub trait Service: Send + Sync {
    /// Returns discovery text for the mounted operation.
    fn help(&self) -> String;
    /// Returns the operation's JSON input schema.
    fn schema(&self) -> Value;
    /// Admits a request or returns its existing invocation on an identical retry.
    ///
    /// Runs in a bounded blocking pool so persistence may block without stopping
    /// protocol dispatch. Flushing a dispatched write does not cancel admission.
    ///
    /// # Errors
    ///
    /// Returns an error when input, authority, idempotency, or admission fails.
    fn call(&self, key: &str, input: Value) -> io::Result<Arc<Invocation>>;
}

/// Holds a host-owned invocation's observable state without scheduling execution.
pub struct Invocation {
    id: String,
    input: Vec<u8>,
    status: Mutex<Vec<u8>>,
    result: watch::Sender<Option<Arc<Vec<u8>>>>,
    cancelled: Arc<AtomicBool>,
}

impl Invocation {
    /// Creates an unfinished invocation with an immutable input document.
    ///
    /// # Examples
    ///
    /// ```
    /// let call = ansi_ninep::Invocation::new("42", serde_json::json!({"query":"9P"}));
    /// assert_eq!(call.id(), "42");
    /// ```
    pub fn new(id: impl Into<String>, input: Value) -> Self {
        Self {
            id: id.into(),
            input: document(&input),
            status: Mutex::new(document(&json!({"state":"running"}))),
            result: watch::channel(None).0,
            cancelled: Arc::default(),
        }
    }

    /// Returns the stable service-local identifier.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the cancellation flag polled by the host's executor.
    pub fn cancellation(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// Publishes a terminal result after the host has retained it durably.
    pub fn finish(&self, result: Value, state: &str) {
        *self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = document(&json!({"state":state}));
        self.result.send_replace(Some(Arc::new(document(&result))));
    }

    pub(crate) fn input(&self) -> Vec<u8> {
        self.input.clone()
    }
    pub(crate) fn status(&self) -> Vec<u8> {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
    pub(crate) async fn result(&self) -> io::Result<Arc<Vec<u8>>> {
        let mut receiver = self.result.subscribe();
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return Ok(result);
            }
            receiver.changed().await.map_err(io::Error::other)?;
        }
    }
}

fn document(value: &Value) -> Vec<u8> {
    format!("{value}\n").into_bytes()
}
