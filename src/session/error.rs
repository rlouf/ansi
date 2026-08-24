use std::error::Error;
use std::fmt;

/// Reports invalid, unavailable, or unreadable durable session state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionError {
    message: String,
}

impl SessionError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for SessionError {}
