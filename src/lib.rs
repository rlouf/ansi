#![warn(missing_docs)]
//! An inspectable agent over a durable runtime, driven from the shell.
//!
//! The binary is the product: `ansi` runs one turn in the current workspace,
//! every turn becomes a queue item on a session in the shared journal, and
//! `ansi sessions show` replays any turn, request, or session exactly as it
//! was. The runtime that runs the turns also runs scheduled and event-driven
//! agents, in this process or behind `ansi serve`.
//!
//! The crate exposes the layers that shape that product: [`interpreter`] is
//! the boundary a user interface talks to, [`host`] runs sessions on the
//! runtime, and `ui` renders a turn in the terminal. The terminal frontend,
//! `ui` and the command line, is the default `tui` feature; without it the
//! crate is the headless host and interpreter.

#[cfg(feature = "tui")]
mod cli;
pub use ansi_host as host;
pub use ansi_interpreter as interpreter;
pub use ansi_learn as learn;
#[cfg(feature = "tui")]
pub use ansi_ui as ui;

#[cfg(feature = "tui")]
pub use crate::cli::run_coding_cli;
