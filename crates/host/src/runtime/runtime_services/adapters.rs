//! Adapts clocks, cancellation, and identifiers to the agent runtime.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use ansi_agent::{AbortReason, AbortSignal, AgentError, Clock, IdSource};
use uuid::Uuid;

/// Reads Unix time from the operating-system clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_millis(&self) -> i64 {
        let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
        let Ok(elapsed) = elapsed else {
            return 0;
        };
        i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
    }
}

/// Shares the first cooperative abort reason across threads.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    reason: Arc<Mutex<Option<AbortReason>>>,
}

impl CancellationToken {
    /// Creates an active cancellation token.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi_agent::{AbortReason, AbortSignal};
    ///
    /// let token = ansi_host::CancellationToken::new();
    /// assert_eq!(token.reason(), None);
    /// assert!(token.cancel(AbortReason::Cancelled));
    /// assert_eq!(token.reason(), Some(AbortReason::Cancelled));
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the first abort reason and reports whether this call won.
    pub fn cancel(&self, reason: AbortReason) -> bool {
        let Ok(mut current) = self.reason.lock() else {
            return false;
        };
        if current.is_some() {
            return false;
        }
        *current = Some(reason);
        true
    }
}

impl AbortSignal for CancellationToken {
    fn reason(&self) -> Option<AbortReason> {
        self.reason.lock().ok().and_then(|reason| *reason)
    }
}

/// Generates opaque UUID version 4 identities with one stable prefix.
#[derive(Clone, Debug)]
pub struct UuidIdSource {
    prefix: String,
}

impl UuidIdSource {
    /// Creates an identity source with a non-empty namespace prefix.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi_agent::IdSource;
    ///
    /// let mut source = ansi_host::UuidIdSource::new("event");
    /// assert!(source.next_id().unwrap().starts_with("event_"));
    /// ```
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
        }
    }
}

impl IdSource for UuidIdSource {
    fn next_id(&mut self) -> Result<String, AgentError> {
        let prefix = self.prefix.trim();
        if prefix.is_empty() {
            return Err(AgentError::identity(
                "UUID identity prefix must not be empty",
            ));
        }
        Ok(format!("{prefix}_{}", Uuid::new_v4()))
    }
}
