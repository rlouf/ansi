//! Separates semantic action contracts from model-specific decoding constraints.

use std::error::Error;
use std::fmt;

use crate::contract::ActionContract;
use crate::model::{CompiledModelSurface, ModelProfile, ModelSurfaceError};

/// Reports an unavailable or failed constraint compilation integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompilerError {
    /// Reports that a selected profile could not compile its action surface.
    Surface {
        /// Stores the typed model-surface compilation failure.
        error: ModelSurfaceError,
    },
    /// Reports a boundary that is intentionally explicit but not yet integrated.
    Unsupported {
        /// Names the integration requiring a concrete upstream API decision.
        integration: &'static str,
    },
}

impl fmt::Display for CompilerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Surface { error } => {
                write!(formatter, "model surface compilation failed: {error}")
            }
            Self::Unsupported { integration } => {
                write!(formatter, "unsupported integration: {integration}")
            }
        }
    }
}

impl Error for CompilerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Surface { error } => Some(error),
            Self::Unsupported {
                integration: _integration,
            } => None,
        }
    }
}

/// Exposes the exact turn surface retained by a compiled constraint.
///
/// Lowering belongs to the harness so raw model output cannot be interpreted
/// against a newer profile or workspace snapshot.
pub trait CompiledConstraint {
    /// Returns the model-facing surface pinned to the compiled turn contract.
    fn surface(&self) -> &CompiledModelSurface;
}

/// Compiles a semantic contract into one model-specific constraint value.
pub trait ConstraintCompiler {
    /// Names the representation consumed by its corresponding model adapter.
    type Compiled: CompiledConstraint;

    /// Compiles one turn's independently derived semantic contract.
    ///
    /// # Errors
    ///
    /// Returns an integration-specific compiler error without falling back to prompt text.
    fn compile(
        &mut self,
        profile: &ModelProfile,
        contract: &ActionContract,
    ) -> Result<Self::Compiled, CompilerError>;
}

/// Preserves a resolved profile and semantic contract as a test constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestingConstraint {
    surface: CompiledModelSurface,
}

impl TestingConstraint {
    /// Returns the resolved profile compiled for this exact turn.
    #[must_use]
    pub const fn profile(&self) -> &ModelProfile {
        self.surface.profile()
    }

    /// Returns the semantic contract preserved for deterministic tests.
    #[must_use]
    pub const fn contract(&self) -> &ActionContract {
        self.surface.contract()
    }

    /// Returns the compiled model-facing surface for this exact turn.
    #[must_use]
    pub const fn surface(&self) -> &CompiledModelSurface {
        &self.surface
    }
}

impl CompiledConstraint for TestingConstraint {
    fn surface(&self) -> &CompiledModelSurface {
        &self.surface
    }
}

/// Provides a deterministic compiler seam without claiming constrained decoding.
#[derive(Debug, Clone, Default)]
pub struct TestingConstraintCompiler {
    history: Vec<TestingConstraint>,
}

impl TestingConstraintCompiler {
    /// Creates a testing compiler with empty compile history.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            history: Vec::new(),
        }
    }

    /// Returns the exact profile-contract pairs compiled in turn order.
    #[must_use]
    pub fn history(&self) -> &[TestingConstraint] {
        &self.history
    }
}

impl ConstraintCompiler for TestingConstraintCompiler {
    type Compiled = TestingConstraint;

    fn compile(
        &mut self,
        profile: &ModelProfile,
        contract: &ActionContract,
    ) -> Result<Self::Compiled, CompilerError> {
        let surface = CompiledModelSurface::new(profile, contract)
            .map_err(|error| CompilerError::Surface { error })?;
        let compiled = TestingConstraint { surface };
        self.history.push(compiled.clone());
        Ok(compiled)
    }
}

/// Marks the future token-level representation produced by the real .txt integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotTxtConstraint {
    surface: CompiledModelSurface,
}

impl CompiledConstraint for DotTxtConstraint {
    fn surface(&self) -> &CompiledModelSurface {
        &self.surface
    }
}

/// Defines the real compiler boundary without guessing the dotlambda API.
#[derive(Debug, Clone, Copy, Default)]
pub struct DotTxtConstraintCompiler;

impl DotTxtConstraintCompiler {
    /// Creates the explicit unimplemented compiler adapter.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ConstraintCompiler for DotTxtConstraintCompiler {
    type Compiled = DotTxtConstraint;

    fn compile(
        &mut self,
        _profile: &ModelProfile,
        _contract: &ActionContract,
    ) -> Result<Self::Compiled, CompilerError> {
        Err(CompilerError::Unsupported {
            integration: ".txt constraint compiler",
        })
    }
}
