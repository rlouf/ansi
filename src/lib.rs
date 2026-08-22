#![forbid(unsafe_code)]
#![warn(missing_docs)]

//! An interactive interpreter for coding agents with knowledge-derived actions.

pub mod capability;
pub mod effect;
pub mod environment;
pub mod frontends;
pub mod provider;
pub mod repl;
pub mod runtime;
pub mod semantic;
pub mod skill;
mod store;
pub mod surface;
pub mod world;

pub use crate::frontends::{run_coding_cli, run_coding_cli_with};
pub use crate::runtime::harness::{Harness, HarnessBuilder, HarnessSession, SessionEnvironment};
pub use crate::surface::compiler::{
    BaselineSchemaCompiler, CompiledSurface, DynamicSchemaCompiler, SchemaConstraintMode,
    StaticSchemaCompiler, SurfaceCompileError, ToolSurfaceCompiler,
};
