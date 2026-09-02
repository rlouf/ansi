#![warn(missing_docs)]

//! An interactive interpreter for coding agents with knowledge-derived actions.
//!
//! The runtime lowers model-visible tool calls to canonical actions, validates
//! them against the workspace state the model actually observed, executes them
//! in a sandboxed world, and journals every request, response, action, and
//! observation so a session can be inspected exactly and resumed after a crash.
//!
//! Two default features can be disabled by embedders: `terminal` (the REPL,
//! the binary, and `run_coding_cli`) and `http` (the Codex and OpenAI
//! adapters and the web tools). The entry points an embedder needs live in
//! [`prelude`]. A bounded task
//! against a scripted model takes one builder, one session, and one loop:
//!
//! ```
//! use std::sync::Arc;
//!
//! use ansi::prelude::*;
//! use ansi::provider::model::{ModelError, ModelEventSink, ModelOutput, ModelRequest};
//! use ansi::provider::model::{ModelRequestMetadata, ModelRequestMode, Prompt};
//! use ansi::capability::CancellationToken;
//!
//! struct Scripted;
//!
//! impl ConversationModel for Scripted {
//!     fn prepare_request(
//!         &self,
//!         prompt: Arc<Prompt>,
//!         mode: ModelRequestMode,
//!     ) -> Result<ModelRequest, ModelError> {
//!         let metadata = ModelRequestMetadata::new("scripted", "test", serde_json::json!({}));
//!         Ok(ModelRequest::new(metadata, mode, prompt, serde_json::json!({})))
//!     }
//!
//!     fn generate(
//!         &mut self,
//!         _request: &ModelRequest,
//!         _events: &mut dyn ModelEventSink,
//!         _cancellation: CancellationToken,
//!     ) -> Result<ModelOutput, ModelError> {
//!         Ok(ModelOutput::text("The workspace is empty."))
//!     }
//! }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let workspace = tempfile::tempdir()?;
//! let harness = Harness::builder()
//!     .world(FilesystemProvider)
//!     .default_profile(ModelProfile::pi())
//!     .environment_discovery(false)
//!     .build()?;
//! let mut agent = harness
//!     .session(workspace.path(), SessionOptions::new())?
//!     .into_agent(Scripted, "Describe the workspace.")?;
//! let outcome = loop {
//!     match agent.step()? {
//!         CodingStepOutcome::Finished { message_index } => break message_index,
//!         CodingStepOutcome::Continue { .. } => continue,
//!     }
//! };
//! assert_eq!(agent.assistant_text(outcome), Some("The workspace is empty."));
//! assert_eq!(agent.trajectory().turns().len(), 1);
//! # Ok(())
//! # }
//! ```

pub mod capability;
#[cfg(feature = "terminal")]
mod cli;
pub mod effect;
pub mod environment;
mod identity;
pub mod interpreter;
pub mod provider;
pub mod runtime;
pub mod semantic;
pub mod skill;
pub mod store;
pub mod surface;
mod transcript;
#[cfg(feature = "terminal")]
pub mod ui;
pub mod world;

#[cfg(feature = "terminal")]
pub use crate::cli::{run_coding_cli, run_coding_cli_with};
pub use crate::runtime::harness::{Harness, HarnessBuilder, HarnessSession, SessionOptions};
pub use crate::surface::compiler::{
    BaselineSchemaCompiler, CompiledSurface, DynamicSchemaCompiler, SchemaConstraintMode,
    StaticSchemaCompiler, SurfaceCompileError, ToolSurfaceCompiler,
};

/// The types an embedder reaches for first, re-exported in one place.
///
/// Everything here also lives at its home module; the prelude only shortens
/// the path from "I have a workspace and a model" to a running agent.
pub mod prelude {
    pub use crate::capability::{Capability, CapabilityOutcome, ToolContract, ToolId};
    pub use crate::interpreter::{
        Interpreter, InterpreterEvent, InterpreterHost, InterpreterRequest, StepBudget,
    };
    pub use crate::provider::model::ConversationModel;
    pub use crate::runtime::agent::{CodingAgent, CodingAgentError, CodingStepOutcome};
    pub use crate::runtime::harness::{Harness, HarnessBuilder, HarnessSession, SessionOptions};
    pub use crate::surface::presentation::StructuredTool;
    pub use crate::surface::profile::ModelProfile;
    pub use crate::world::filesystem::FilesystemProvider;
}
