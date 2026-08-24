//! Defines branchable session transcripts independently of storage and user interfaces.

mod error;
pub(crate) mod output;
pub(crate) mod transcript;

pub use error::SessionError;
