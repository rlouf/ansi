//! Per-session 9P environments, mounted tool services, VM shell backend, and terminal forwarding.

pub(crate) mod actions;
pub(crate) mod environment;
pub mod llm_proxy;
pub mod services;
pub(crate) mod shell_backend;
pub mod terminal;
pub mod vm;
