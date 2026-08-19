//! Compiles one exact semantic action contract into a model generation surface.

use std::error::Error;
use std::fmt;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::provider::model::ModelToolDefinition;
use crate::semantic::contract::ActionContract;
use crate::surface::presentation::ModelSurface;

/// Identifies the generation-time constraint condition used for one turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintMode {
    /// Supplies the authored tool surface without a constrained decoder.
    Unconstrained,
    /// Supplies the authored static schemas to a schema-aware decoder.
    Static,
    /// Supplies knowledge-derived domains to a dynamic decoder.
    Dynamic,
}

/// An exact-turn provider surface paired with the semantic contract it encodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledSurface {
    mode: ConstraintMode,
    definitions: Vec<ModelToolDefinition>,
    contract: ActionContract,
}

impl CompiledSurface {
    /// Creates an artifact for a custom compiler implementation.
    #[must_use]
    pub fn new(
        mode: ConstraintMode,
        definitions: Vec<ModelToolDefinition>,
        contract: ActionContract,
    ) -> Self {
        Self {
            mode,
            definitions,
            contract,
        }
    }

    /// Returns the constraint condition represented by this artifact.
    #[must_use]
    pub const fn mode(&self) -> ConstraintMode {
        self.mode
    }

    /// Returns the exact provider-visible definitions for this turn.
    #[must_use]
    pub fn definitions(&self) -> &[ModelToolDefinition] {
        &self.definitions
    }

    /// Returns the exact semantic domain used to compile this artifact.
    #[must_use]
    pub const fn contract(&self) -> &ActionContract {
        &self.contract
    }
}

/// Reports that a generation surface could not be compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileError {
    /// The requested compiler backend is deliberately not linked.
    Unsupported {
        /// Human-readable integration name.
        integration: &'static str,
    },
    /// A programmatic compiler rejected the surface or semantic contract.
    InvalidSurface {
        /// Bounded diagnostic suitable for a CLI error.
        message: String,
    },
}

impl fmt::Display for CompileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { integration } => {
                write!(formatter, "unsupported compiler integration: {integration}")
            }
            Self::InvalidSurface { message } => formatter.write_str(message),
        }
    }
}

impl Error for CompileError {}

/// Converts an authored profile surface and current semantic contract into the
/// exact artifact passed to a model adapter.
pub trait ActionCompiler: Send + Sync {
    /// Compiles one model turn without weakening executor-side revalidation.
    ///
    /// # Errors
    ///
    /// Returns a typed failure rather than silently falling back to another
    /// constraint condition.
    fn compile(
        &self,
        surface: &ModelSurface,
        contract: &ActionContract,
    ) -> Result<CompiledSurface, CompileError>;
}

/// Compatibility baseline that performs no constrained-decoding compilation.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnconstrainedCompiler;

impl UnconstrainedCompiler {
    /// Creates the baseline compiler.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ActionCompiler for UnconstrainedCompiler {
    fn compile(
        &self,
        surface: &ModelSurface,
        contract: &ActionContract,
    ) -> Result<CompiledSurface, CompileError> {
        Ok(CompiledSurface::new(
            ConstraintMode::Unconstrained,
            surface.definitions().to_vec(),
            contract.clone(),
        ))
    }
}

/// Static-schema condition using the profile-authored JSON Schemas.
#[derive(Debug, Clone, Copy, Default)]
pub struct StaticSchemaCompiler;

impl StaticSchemaCompiler {
    /// Creates the static-schema compiler.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ActionCompiler for StaticSchemaCompiler {
    fn compile(
        &self,
        surface: &ModelSurface,
        contract: &ActionContract,
    ) -> Result<CompiledSurface, CompileError> {
        Ok(CompiledSurface::new(
            ConstraintMode::Static,
            surface.definitions().to_vec(),
            contract.clone(),
        ))
    }
}

/// Explicit `.txt` dynamic-domain boundary.
///
/// The repository does not guess an external `.txt` API. Applications can
/// implement [`ActionCompiler`] directly today; this packaged marker fails
/// clearly until a concrete backend is linked.
#[derive(Debug, Clone, Copy, Default)]
pub struct DotTxtCompiler;

impl DotTxtCompiler {
    /// Creates the explicit dynamic compiler boundary.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ActionCompiler for DotTxtCompiler {
    fn compile(
        &self,
        _surface: &ModelSurface,
        _contract: &ActionContract,
    ) -> Result<CompiledSurface, CompileError> {
        Err(CompileError::Unsupported {
            integration: ".txt dynamic action domains",
        })
    }
}
