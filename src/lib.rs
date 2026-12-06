//! Terminal frontend to the ansi namespace.
#[cfg(feature = "tui")]
pub mod cli;
pub use ansi_interpreter as interpreter;
#[cfg(feature = "tui")]
pub use ansi_ui as ui;
#[cfg(feature = "tui")]
pub use cli::run_coding_cli;
