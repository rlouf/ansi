#![warn(missing_docs)]

//! An interactive interpreter for coding agents with knowledge-derived actions.

pub mod capability;
mod cli;
pub mod effect;
pub mod environment;
mod identity;
pub mod interpreter;
pub mod provider;
pub mod runtime;
pub mod semantic;
pub mod skill;
mod store;
pub mod surface;
mod transcript;
pub mod ui;
pub mod world;

pub use crate::cli::{run_coding_cli, run_coding_cli_with};
pub use crate::runtime::harness::{Harness, HarnessBuilder, HarnessSession, SessionOptions};
pub use crate::surface::compiler::{
    BaselineSchemaCompiler, CompiledSurface, DynamicSchemaCompiler, SchemaConstraintMode,
    StaticSchemaCompiler, SurfaceCompileError, ToolSurfaceCompiler,
};
