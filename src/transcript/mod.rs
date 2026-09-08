//! The words a transcript is made of: what a person submitted and what it produced.
//!
//! Persistence lives in the runtime's journal and user interfaces render the
//! entries; this module owns neither, only the vocabulary they share.

mod error;
pub(crate) mod output;

pub use self::error::SessionError;
