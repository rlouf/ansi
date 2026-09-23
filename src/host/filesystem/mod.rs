//! Mounted services as buffered request/reply files, and their binding to
//! the host's durable runtime.
//!
//! The file mechanics here own handles, not execution or persistence. A
//! service accepts work into its runtime on the first nonempty read.
//! Closing the file drops an observer; it must never cancel accepted work.
//! `exec` binds those files to the runtime's command execution.

mod exchange;
mod exec;
mod namespace;
mod service;
#[cfg(test)]
mod tests;

pub use exchange::{Exchange, Limits};
pub use exec::exec_namespace;
pub use namespace::{File, Namespace};
pub use service::{Request, RequestId, Service};
