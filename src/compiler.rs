//! Separates semantic action contracts from model-specific decoding constraints.

use std::error::Error;
use std::fmt;

use crate::contract::EffectiveActionContract;
use crate::model::{CompiledModelSurface, ModelProfile, ModelSurfaceError};

/// Identifies the requested generation-time constraint condition.
///
/// Every mode still uses the same exact-turn surface for defensive lowering
/// and the same executor checks after generation.
///
/// # Examples
///
/// ```
/// use harness::compiler::ConstraintMode;
///
/// let mode = ConstraintMode::Unconstrained;
/// assert_eq!(mode, ConstraintMode::Unconstrained);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintMode {
    /// Applies no token-level generation constraint.
    Unconstrained,
    /// Requests stable action syntax and static argument-type constraints.
    Static,
    /// Requests knowledge-derived runtime domains and refinements.
    Dynamic,
}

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
    /// Reports disagreement between the requested and returned constraint mode.
    ModeMismatch {
        /// Stores the mode requested from the compiler.
        requested: ConstraintMode,
        /// Stores the mode reported by the compiled artifact.
        compiled: ConstraintMode,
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
            Self::ModeMismatch {
                requested,
                compiled,
            } => write!(
                formatter,
                "compiler requested {requested:?} constraints but returned {compiled:?}"
            ),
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
            Self::ModeMismatch {
                requested: _requested,
                compiled: _compiled,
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

    /// Returns the generation constraint condition represented by this artifact.
    fn mode(&self) -> ConstraintMode;
}

/// Compiles an effective contract into one model-specific constraint value.
pub trait ConstraintCompiler {
    /// Names the representation consumed by its corresponding model adapter.
    type Compiled: CompiledConstraint;

    /// Returns the generation constraint condition requested from this compiler.
    fn mode(&self) -> ConstraintMode;

    /// Compiles one turn's normalized effective contract.
    ///
    /// # Errors
    ///
    /// Returns an integration-specific compiler error without falling back to prompt text.
    fn compile(
        &mut self,
        profile: &ModelProfile,
        contract: &EffectiveActionContract,
    ) -> Result<Self::Compiled, CompilerError>;
}

/// Preserves a resolved profile and effective contract as a test constraint.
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

    /// Returns the effective contract preserved for deterministic tests.
    #[must_use]
    pub const fn contract(&self) -> &EffectiveActionContract {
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

    fn mode(&self) -> ConstraintMode {
        ConstraintMode::Unconstrained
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

    fn mode(&self) -> ConstraintMode {
        ConstraintMode::Unconstrained
    }

    fn compile(
        &mut self,
        profile: &ModelProfile,
        contract: &EffectiveActionContract,
    ) -> Result<Self::Compiled, CompilerError> {
        let surface = CompiledModelSurface::new(profile, contract)
            .map_err(|error| CompilerError::Surface { error })?;
        let compiled = TestingConstraint { surface };
        self.history.push(compiled.clone());
        Ok(compiled)
    }
}

/// Carries the exact-turn lowering surface without constraining generation.
///
/// # Examples
///
/// ```
/// use harness::compiler::{CompiledConstraint, ConstraintCompiler, ConstraintMode,
///     UnconstrainedCompiler};
/// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
/// use harness::knowledge::KnowledgeState;
/// use harness::model::{ActionSurfaceProfile, ModelProfile, ProfileIdentity};
///
/// let profile = ModelProfile::new(
///     ProfileIdentity::new("baseline"),
///     ActionSurfaceProfile::StructuredJson,
/// );
/// let semantic = build_action_contract(&KnowledgeState::default());
/// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
///     .unwrap().effective;
/// let compiled = UnconstrainedCompiler::new().compile(&profile, &contract).unwrap();
/// assert_eq!(compiled.mode(), ConstraintMode::Unconstrained);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnconstrainedConstraint {
    surface: CompiledModelSurface,
}

impl CompiledConstraint for UnconstrainedConstraint {
    fn surface(&self) -> &CompiledModelSurface {
        &self.surface
    }

    fn mode(&self) -> ConstraintMode {
        ConstraintMode::Unconstrained
    }
}

/// Resolves only the mode-independent defensive lowering surface.
///
/// This compiler is the real V0 baseline: it provides no decoder or token
/// mask to the model.
///
/// # Examples
///
/// ```
/// use harness::compiler::{ConstraintCompiler, ConstraintMode, UnconstrainedCompiler};
///
/// let compiler = UnconstrainedCompiler::new();
/// assert_eq!(compiler.mode(), ConstraintMode::Unconstrained);
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct UnconstrainedCompiler;

impl UnconstrainedCompiler {
    /// Creates the no-generation-constraint baseline compiler.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ConstraintCompiler for UnconstrainedCompiler {
    type Compiled = UnconstrainedConstraint;

    fn mode(&self) -> ConstraintMode {
        ConstraintMode::Unconstrained
    }

    fn compile(
        &mut self,
        profile: &ModelProfile,
        contract: &EffectiveActionContract,
    ) -> Result<Self::Compiled, CompilerError> {
        let surface = CompiledModelSurface::new(profile, contract)
            .map_err(|error| CompilerError::Surface { error })?;
        Ok(UnconstrainedConstraint { surface })
    }
}

/// Marks the unavailable representation for a static decoder constraint.
///
/// This type is uninhabited because no static schema transport or decoder API
/// has been selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticSchemaConstraint {}

impl CompiledConstraint for StaticSchemaConstraint {
    fn surface(&self) -> &CompiledModelSurface {
        match *self {}
    }

    fn mode(&self) -> ConstraintMode {
        ConstraintMode::Static
    }
}

/// Defines the static-syntax compiler boundary without emulating enforcement.
///
/// # Examples
///
/// ```
/// use harness::compiler::{ConstraintCompiler, ConstraintMode, StaticSchemaCompiler};
///
/// let compiler = StaticSchemaCompiler::new();
/// assert_eq!(compiler.mode(), ConstraintMode::Static);
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct StaticSchemaCompiler;

impl StaticSchemaCompiler {
    /// Creates the explicit unimplemented static schema adapter.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ConstraintCompiler for StaticSchemaCompiler {
    type Compiled = StaticSchemaConstraint;

    fn mode(&self) -> ConstraintMode {
        ConstraintMode::Static
    }

    fn compile(
        &mut self,
        _profile: &ModelProfile,
        _contract: &EffectiveActionContract,
    ) -> Result<Self::Compiled, CompilerError> {
        Err(CompilerError::Unsupported {
            integration: "static schema constraint compiler",
        })
    }
}

/// Marks the unavailable representation produced by the real .txt integration.
///
/// This type is uninhabited because the dotlambda compiler API remains unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DotTxtConstraint {}

impl CompiledConstraint for DotTxtConstraint {
    fn surface(&self) -> &CompiledModelSurface {
        match *self {}
    }

    fn mode(&self) -> ConstraintMode {
        ConstraintMode::Dynamic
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

    fn mode(&self) -> ConstraintMode {
        ConstraintMode::Dynamic
    }

    fn compile(
        &mut self,
        _profile: &ModelProfile,
        _contract: &EffectiveActionContract,
    ) -> Result<Self::Compiled, CompilerError> {
        Err(CompilerError::Unsupported {
            integration: ".txt constraint compiler",
        })
    }
}
