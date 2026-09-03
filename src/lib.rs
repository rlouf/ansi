#![warn(missing_docs)]
//! An inspectable agent REPL over a durable runtime.
//!
//! The binary is the product: `ansi` opens a session in the current
//! workspace, every turn becomes a queue item on a session in the shared
//! journal, and the REPL can show any turn, request, or session exactly as it
//! was. The runtime that runs the turns also runs scheduled and event-driven
//! agents, in this process or behind `ansi serve`.
//!
//! The crate exposes the layers that shape that product: [`interpreter`] is
//! the boundary a user interface talks to, [`host`] runs sessions on the
//! runtime, and [`ui`] is the terminal.

#[cfg(feature = "terminal")]
mod cli;
pub mod host;
pub mod interpreter;
mod transcript;
#[cfg(feature = "terminal")]
pub mod ui;

#[cfg(feature = "terminal")]
pub use crate::cli::run_coding_cli;
