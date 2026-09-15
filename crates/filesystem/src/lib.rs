//! Projects mounted services as buffered request/reply files.
//!
//! This crate owns file-handle mechanics, not execution or persistence. A
//! service accepts work into its runtime on the first nonempty read. Closing
//! the file drops an observer; it must never cancel accepted work.

#![warn(missing_docs)]

mod exchange;
mod namespace;
mod service;

pub use exchange::{Exchange, Limits};
pub use namespace::{File, Namespace};
pub use service::{Request, RequestId, Service};
