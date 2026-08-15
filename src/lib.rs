#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! Provides a typed bootstrap harness for state-refined coding-agent actions.

pub mod actions;
pub mod compiler;
pub mod context;
pub mod contract;
pub mod executor;
pub mod harness;
pub mod knowledge;
pub mod model;
pub mod observations;
pub mod types;
pub mod workspace;
