//! Defines the synchronous one-action model boundary and a deterministic fake.

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::actions::{Action, ActionKind, Read, RunTests, Search};
use crate::context::{ContextConfig, ModelContext};
use crate::contract::ActionContract;
use crate::types::{FileRef, TestRef};

/// Identifies the resolved model-facing harness profile used for one run.
///
/// Keeping this separate from a provider or model name lets experiments vary
/// the harness ABI while holding model inference fixed.
///
/// # Examples
///
/// ```
/// use harness::model::ProfileIdentity;
///
/// let identity = ProfileIdentity::new("generic-tools");
/// assert_eq!(identity.as_str(), "generic-tools");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileIdentity(String);

impl ProfileIdentity {
    /// Creates an opaque identity for one resolved profile.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the stable profile identity used by traces and evaluations.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Selects how the canonical action DSL is represented to a model.
///
/// # Examples
///
/// ```
/// use harness::model::ActionSurfaceProfile;
///
/// let surface = ActionSurfaceProfile::StructuredJson;
/// assert_eq!(surface, ActionSurfaceProfile::StructuredJson);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionSurfaceProfile {
    /// Uses the canonical tagged JSON representation for every action.
    StructuredJson,
    /// Uses typed shell commands where available and structured actions elsewhere.
    HybridTypedShell,
}

impl ActionSurfaceProfile {
    /// Returns the model presentation selected for one canonical action kind.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::actions::ActionKind;
    /// use harness::model::{ActionPresentation, ActionSurfaceProfile};
    ///
    /// let profile = ActionSurfaceProfile::HybridTypedShell;
    /// assert_eq!(
    ///     profile.presentation_for(ActionKind::RunTests),
    ///     ActionPresentation::TypedShell,
    /// );
    /// assert_eq!(
    ///     profile.presentation_for(ActionKind::Finish),
    ///     ActionPresentation::StructuredJson,
    /// );
    /// ```
    #[must_use]
    pub const fn presentation_for(self, kind: ActionKind) -> ActionPresentation {
        match self {
            Self::StructuredJson => ActionPresentation::StructuredJson,
            Self::HybridTypedShell => match kind {
                ActionKind::Read => ActionPresentation::TypedShell,
                ActionKind::Search => ActionPresentation::TypedShell,
                ActionKind::Edit => ActionPresentation::StructuredJson,
                ActionKind::RunTests => ActionPresentation::TypedShell,
                ActionKind::Finish => ActionPresentation::StructuredJson,
            },
        }
    }
}

/// Identifies one model-facing representation of a canonical action.
///
/// # Examples
///
/// ```
/// use harness::model::ActionPresentation;
///
/// assert_eq!(
///     ActionPresentation::StructuredJson,
///     ActionPresentation::StructuredJson,
/// );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionPresentation {
    /// Uses the harness's canonical tagged JSON action representation.
    StructuredJson,
    /// Uses the deliberately small typed shell command language.
    TypedShell,
}

/// Records provider-reported token usage for one model generation.
///
/// Usage remains optional on [`ModelOutput`] because deterministic test models
/// and some future local inference adapters may not report it.
///
/// # Examples
///
/// ```
/// use harness::model::ModelUsage;
///
/// let usage = ModelUsage {
///     input_tokens: 12,
///     output_tokens: 4,
/// };
/// assert_eq!(usage.output_tokens, 4);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    /// Stores the number of tokens supplied to the model.
    pub input_tokens: u64,
    /// Stores the number of tokens emitted by the model.
    pub output_tokens: u64,
}

/// Preserves one raw model emission before semantic lowering.
///
/// The presentation is explicit because the same text may have different
/// meanings under different model-facing action languages.
///
/// # Examples
///
/// ```
/// use harness::model::{ActionPresentation, ModelOutput};
///
/// let output = ModelOutput {
///     presentation: ActionPresentation::TypedShell,
///     text: "cat src/lib.rs".to_owned(),
///     usage: None,
/// };
/// assert_eq!(output.text, "cat src/lib.rs");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOutput {
    /// Identifies the surface language used by the emitted text.
    pub presentation: ActionPresentation,
    /// Stores the exact text emitted by the model.
    pub text: String,
    /// Stores provider usage when the adapter can establish it.
    pub usage: Option<ModelUsage>,
}

/// Distinguishes raw model output from trusted canonical test input.
///
/// Production adapters should return [`Self::Output`]. [`Self::Canonical`] is
/// an explicit seam for deterministic semantic tests; its action still passes
/// through defensive contract validation before execution.
///
/// # Examples
///
/// ```
/// use harness::actions::{Action, Search};
/// use harness::model::ModelGeneration;
///
/// let generation = ModelGeneration::Canonical(Action::Search(Search::new("retry")));
/// assert!(matches!(generation, ModelGeneration::Canonical(_)));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelGeneration {
    /// Carries exact text that the harness must lower through the turn surface.
    Output(ModelOutput),
    /// Carries an already typed action supplied by a trusted semantic test double.
    Canonical(Action),
}

/// Describes the model-facing ABI selected independently of harness semantics.
///
/// # Examples
///
/// ```
/// use harness::model::{ActionSurfaceProfile, ModelProfile, ProfileIdentity};
///
/// let profile = ModelProfile::new(
///     ProfileIdentity::new("generic-shell"),
///     ActionSurfaceProfile::HybridTypedShell,
/// );
/// assert_eq!(profile.identity().as_str(), "generic-shell");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProfile {
    identity: ProfileIdentity,
    action_surface: ActionSurfaceProfile,
    context: ContextConfig,
}

impl ModelProfile {
    /// Creates one resolved profile with the default bounded context policy.
    #[must_use]
    pub fn new(identity: ProfileIdentity, action_surface: ActionSurfaceProfile) -> Self {
        Self {
            identity,
            action_surface,
            context: ContextConfig::default(),
        }
    }

    /// Replaces the model-visible context policy without changing action semantics.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::context::{ContextConfig, ObservationFormat, WorkspaceView};
    /// use harness::model::{ActionSurfaceProfile, ModelProfile, ProfileIdentity};
    ///
    /// let context = ContextConfig::new(WorkspaceView::None, 2, ObservationFormat::NativeLike);
    /// let profile = ModelProfile::new(
    ///     ProfileIdentity::new("minimal-shell"),
    ///     ActionSurfaceProfile::HybridTypedShell,
    /// ).with_context(context.clone());
    /// assert_eq!(profile.context(), &context);
    /// ```
    #[must_use]
    pub fn with_context(mut self, context: ContextConfig) -> Self {
        self.context = context;
        self
    }

    /// Returns the stable profile identity recorded in each trace entry.
    #[must_use]
    pub const fn identity(&self) -> &ProfileIdentity {
        &self.identity
    }

    /// Returns the selected model-facing action representation.
    #[must_use]
    pub const fn action_surface(&self) -> ActionSurfaceProfile {
        self.action_surface
    }

    /// Returns the model-visible context policy for this resolved profile.
    #[must_use]
    pub const fn context(&self) -> &ContextConfig {
        &self.context
    }
}

/// Reports why structured JSON could not become one valid typed action.
///
/// # Examples
///
/// ```
/// use harness::model::StructuredJsonError;
///
/// let error = StructuredJsonError::NonCanonicalJson;
/// assert_eq!(error.to_string(), "structured JSON is not canonical");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StructuredJsonError {
    /// Reports text that cannot deserialize into exactly one typed action.
    MalformedJson {
        /// Stores the parser failure without treating it as authoritative state.
        message: String,
    },
    /// Reports a typed action that unexpectedly could not be serialized.
    SerializationFailed {
        /// Stores the serializer failure for adapter diagnostics.
        message: String,
    },
    /// Reports valid action JSON whose spelling is not the canonical encoding.
    NonCanonicalJson,
    /// Reports a decoded action rejected by the exact semantic turn contract.
    ContractViolation {
        /// Stores the typed action that failed defensive validation.
        action: Action,
    },
}

impl fmt::Display for StructuredJsonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedJson { message } => {
                write!(formatter, "malformed structured JSON: {message}")
            }
            Self::SerializationFailed { message } => {
                write!(formatter, "structured JSON serialization failed: {message}")
            }
            Self::NonCanonicalJson => formatter.write_str("structured JSON is not canonical"),
            Self::ContractViolation { action } => {
                write!(
                    formatter,
                    "decoded action is outside the turn contract: {action:?}"
                )
            }
        }
    }
}

impl Error for StructuredJsonError {}

/// Encodes canonical tagged JSON against one owned semantic turn contract.
///
/// The codec accepts only the exact serialization emitted by the harness. This
/// gives model adapters one unambiguous document while the semantic contract
/// remains the authority over runtime values.
///
/// # Examples
///
/// ```
/// use harness::contract::build_action_contract;
/// use harness::knowledge::KnowledgeState;
/// use harness::model::StructuredJsonCodec;
///
/// let contract = build_action_contract(&KnowledgeState::default());
/// let codec = StructuredJsonCodec::new(&contract);
/// assert!(codec.decode("{}").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredJsonCodec {
    contract: ActionContract,
}

impl StructuredJsonCodec {
    /// Creates a codec pinned to one exact semantic action contract.
    #[must_use]
    pub fn new(contract: &ActionContract) -> Self {
        Self {
            contract: contract.clone(),
        }
    }

    /// Returns the semantic contract owned by this turn codec.
    #[must_use]
    pub const fn contract(&self) -> &ActionContract {
        &self.contract
    }

    /// Encodes one valid action using its canonical tagged JSON representation.
    ///
    /// # Errors
    ///
    /// Returns a contract violation before serialization when the action is
    /// outside this turn's runtime-refined domain.
    pub fn encode(&self, action: &Action) -> Result<String, StructuredJsonError> {
        self.ensure_allowed(action)?;
        serde_json::to_string(action).map_err(|error| StructuredJsonError::SerializationFailed {
            message: error.to_string(),
        })
    }

    /// Decodes exactly one canonical tagged JSON document into a valid action.
    ///
    /// # Errors
    ///
    /// Returns a parse, canonicalization, serialization, or contract error. No
    /// decoded action crosses the executor boundary through this method.
    pub fn decode(&self, document: &str) -> Result<Action, StructuredJsonError> {
        let action: Action =
            serde_json::from_str(document).map_err(|error| StructuredJsonError::MalformedJson {
                message: error.to_string(),
            })?;
        let canonical = serde_json::to_string(&action).map_err(|error| {
            StructuredJsonError::SerializationFailed {
                message: error.to_string(),
            }
        })?;
        if canonical != document {
            return Err(StructuredJsonError::NonCanonicalJson);
        }
        self.ensure_allowed(&action)?;
        Ok(action)
    }

    fn ensure_allowed(&self, action: &Action) -> Result<(), StructuredJsonError> {
        if self.contract.allows(action) {
            return Ok(());
        }
        Err(StructuredJsonError::ContractViolation {
            action: action.clone(),
        })
    }
}

/// Reports why command-shaped model output could not become a typed action.
///
/// # Examples
///
/// ```
/// use harness::model::TypedShellError;
///
/// let error = TypedShellError::WrongArity { command: "cat" };
/// assert_eq!(error.to_string(), "cat received the wrong number of arguments");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypedShellError {
    /// Reports shell-word syntax that cannot be parsed.
    MalformedSyntax,
    /// Reports valid shell words whose spelling is not the one canonical encoding.
    NonCanonicalSyntax,
    /// Reports a command outside the deliberately small typed command language.
    UnsupportedCommand {
        /// Stores the unsupported command name.
        command: String,
    },
    /// Reports an incorrect argument count for a supported command.
    WrongArity {
        /// Stores the supported command whose arguments were invalid.
        command: &'static str,
    },
    /// Reports a readable file without an authoritative surface label.
    MissingFileLabel {
        /// Stores the file omitted from the label map.
        file: FileRef,
    },
    /// Reports a runnable test without an authoritative surface label.
    MissingTestLabel {
        /// Stores the test omitted from the label map.
        test: TestRef,
    },
    /// Reports one file label assigned to multiple readable references.
    AmbiguousFileLabel {
        /// Stores the label that cannot resolve uniquely.
        label: String,
    },
    /// Reports one test label assigned to multiple runnable references.
    AmbiguousTestLabel {
        /// Stores the label that cannot resolve uniquely.
        label: String,
    },
    /// Reports a decoded file label absent from the compiled turn domain.
    UnknownFileLabel {
        /// Stores the model-generated label.
        label: String,
    },
    /// Reports a decoded test label absent from the compiled turn domain.
    UnknownTestLabel {
        /// Stores the model-generated label.
        label: String,
    },
    /// Reports an action intentionally excluded from command-shaped encoding.
    StructuredActionRequired {
        /// Stores the semantic action name.
        action: &'static str,
    },
    /// Reports a decoded action rejected by the exact semantic turn contract.
    ContractViolation {
        /// Stores the typed action that failed defensive validation.
        action: Action,
    },
}

impl fmt::Display for TypedShellError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedSyntax => formatter.write_str("malformed typed shell syntax"),
            Self::NonCanonicalSyntax => formatter.write_str("typed shell syntax is not canonical"),
            Self::UnsupportedCommand { command } => {
                write!(formatter, "unsupported typed shell command: {command}")
            }
            Self::WrongArity { command } => {
                write!(
                    formatter,
                    "{command} received the wrong number of arguments"
                )
            }
            Self::MissingFileLabel { file } => {
                write!(formatter, "readable file {file} has no surface label")
            }
            Self::MissingTestLabel { test } => {
                write!(formatter, "runnable test {test} has no surface label")
            }
            Self::AmbiguousFileLabel { label } => {
                write!(formatter, "file surface label is ambiguous: {label}")
            }
            Self::AmbiguousTestLabel { label } => {
                write!(formatter, "test surface label is ambiguous: {label}")
            }
            Self::UnknownFileLabel { label } => {
                write!(formatter, "unknown file surface label: {label}")
            }
            Self::UnknownTestLabel { label } => {
                write!(formatter, "unknown test surface label: {label}")
            }
            Self::StructuredActionRequired { action } => {
                write!(formatter, "{action} requires structured action encoding")
            }
            Self::ContractViolation { action } => {
                write!(
                    formatter,
                    "decoded action is outside the turn contract: {action:?}"
                )
            }
        }
    }
}

impl Error for TypedShellError {}

/// Encodes and decodes a small command surface against one owned turn contract.
///
/// The codec never invokes a shell. Its owned resolver prevents a later
/// workspace refresh from reinterpreting text generated for an older turn.
///
/// # Examples
///
/// ```
/// use harness::contract::build_action_contract;
/// use harness::knowledge::KnowledgeState;
/// use harness::model::TypedShellCodec;
///
/// let contract = build_action_contract(&KnowledgeState::default());
/// let codec = TypedShellCodec::new(&contract).unwrap();
/// assert!(codec.decode("cat missing.rs").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedShellCodec {
    contract: ActionContract,
    files_by_label: BTreeMap<String, FileRef>,
    tests_by_label: BTreeMap<String, TestRef>,
}

impl TypedShellCodec {
    /// Creates an owned resolver for one exact semantic action contract.
    ///
    /// # Errors
    ///
    /// Returns a typed error when a runtime-domain reference has no label or
    /// when multiple references have the same model-facing label.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::contract::build_action_contract;
    /// use harness::knowledge::KnowledgeState;
    /// use harness::model::TypedShellCodec;
    ///
    /// let contract = build_action_contract(&KnowledgeState::default());
    /// assert!(TypedShellCodec::new(&contract).is_ok());
    /// ```
    pub fn new(contract: &ActionContract) -> Result<Self, TypedShellError> {
        let mut files_by_label = BTreeMap::new();
        for file in &contract.readable_files {
            let Some(label) = contract.readable_file_labels.get(file) else {
                return Err(TypedShellError::MissingFileLabel { file: *file });
            };
            let label = label.as_str().to_owned();
            let Some(existing) = files_by_label.insert(label.clone(), *file) else {
                continue;
            };
            if existing != *file {
                return Err(TypedShellError::AmbiguousFileLabel { label });
            }
        }

        let mut tests_by_label = BTreeMap::new();
        for test in &contract.runnable_tests {
            let Some(label) = contract.runnable_test_labels.get(test) else {
                return Err(TypedShellError::MissingTestLabel { test: *test });
            };
            let label = label.clone();
            let Some(existing) = tests_by_label.insert(label.clone(), *test) else {
                continue;
            };
            if existing != *test {
                return Err(TypedShellError::AmbiguousTestLabel { label });
            }
        }

        Ok(Self {
            contract: contract.clone(),
            files_by_label,
            tests_by_label,
        })
    }

    /// Encodes one supported typed action using canonical shell words.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an action outside the owned contract or for
    /// structured-only `Edit` and `Finish` actions.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::actions::{Action, Search};
    /// use harness::contract::build_action_contract;
    /// use harness::knowledge::KnowledgeState;
    /// use harness::model::TypedShellCodec;
    ///
    /// let mut state = KnowledgeState::default();
    /// state.files.insert(
    ///     harness::types::FileId::new(1),
    ///     harness::types::KnownFile::new(
    ///         harness::types::FileRef::new(harness::types::FileId::new(1)),
    ///         harness::types::RelativePath::new("src/lib.rs"),
    ///     ),
    /// );
    /// let codec = TypedShellCodec::new(&build_action_contract(&state)).unwrap();
    /// assert_eq!(codec.encode(&Action::Search(Search::new("retry"))).unwrap(), "rg retry");
    /// ```
    pub fn encode(&self, action: &Action) -> Result<String, TypedShellError> {
        match action {
            Action::Read(read) => {
                self.ensure_allowed(action)?;
                let Some(label) = self.contract.readable_file_labels.get(&read.file) else {
                    return Err(TypedShellError::MissingFileLabel { file: read.file });
                };
                Ok(shell_words::join(["cat", label.as_str()]))
            }
            Action::Search(search) => {
                self.ensure_allowed(action)?;
                Ok(shell_words::join(["rg", search.query.as_str()]))
            }
            Action::Edit(_edit) => {
                Err(TypedShellError::StructuredActionRequired { action: "edit" })
            }
            Action::RunTests(run) => {
                self.ensure_allowed(action)?;
                let mut words = vec![String::from("pytest")];
                for test in &run.tests {
                    let Some(label) = self.contract.runnable_test_labels.get(test) else {
                        return Err(TypedShellError::MissingTestLabel { test: *test });
                    };
                    words.push(label.clone());
                }
                Ok(shell_words::join(words))
            }
            Action::Finish(_finish) => {
                Err(TypedShellError::StructuredActionRequired { action: "finish" })
            }
        }
    }

    /// Decodes canonical command text into one action from the owned turn domain.
    ///
    /// # Errors
    ///
    /// Returns a typed syntax, command, label, or contract error. The command
    /// is never executed by a shell.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::contract::build_action_contract;
    /// use harness::knowledge::KnowledgeState;
    /// use harness::model::{TypedShellCodec, TypedShellError};
    ///
    /// let codec = TypedShellCodec::new(&build_action_contract(&KnowledgeState::default())).unwrap();
    /// assert_eq!(
    ///     codec.decode("ls"),
    ///     Err(TypedShellError::UnsupportedCommand { command: "ls".to_owned() }),
    /// );
    /// ```
    pub fn decode(&self, command: &str) -> Result<Action, TypedShellError> {
        let words =
            shell_words::split(command).map_err(|_error| TypedShellError::MalformedSyntax)?;
        if shell_words::join(&words) != command {
            return Err(TypedShellError::NonCanonicalSyntax);
        }
        let Some((command, arguments)) = words.split_first() else {
            return Err(TypedShellError::MalformedSyntax);
        };

        let action = match command.as_str() {
            "cat" => self.decode_read(arguments)?,
            "rg" => self.decode_search(arguments)?,
            "pytest" => self.decode_tests(arguments)?,
            unsupported => {
                return Err(TypedShellError::UnsupportedCommand {
                    command: unsupported.to_owned(),
                });
            }
        };
        self.ensure_allowed(&action)?;
        Ok(action)
    }

    fn decode_read(&self, arguments: &[String]) -> Result<Action, TypedShellError> {
        let [label] = arguments else {
            return Err(TypedShellError::WrongArity { command: "cat" });
        };
        let Some(file) = self.files_by_label.get(label) else {
            return Err(TypedShellError::UnknownFileLabel {
                label: label.clone(),
            });
        };
        Ok(Action::Read(Read::new(*file)))
    }

    fn decode_search(&self, arguments: &[String]) -> Result<Action, TypedShellError> {
        let [query] = arguments else {
            return Err(TypedShellError::WrongArity { command: "rg" });
        };
        Ok(Action::Search(Search::new(query)))
    }

    fn decode_tests(&self, arguments: &[String]) -> Result<Action, TypedShellError> {
        if arguments.is_empty() {
            return Err(TypedShellError::WrongArity { command: "pytest" });
        }
        let mut tests = Vec::new();
        for label in arguments {
            let Some(test) = self.tests_by_label.get(label) else {
                return Err(TypedShellError::UnknownTestLabel {
                    label: label.clone(),
                });
            };
            tests.push(*test);
        }
        Ok(Action::RunTests(RunTests::new(tests)))
    }

    fn ensure_allowed(&self, action: &Action) -> Result<(), TypedShellError> {
        if self.contract.allows(action) {
            return Ok(());
        }
        Err(TypedShellError::ContractViolation {
            action: action.clone(),
        })
    }
}

/// Reports compilation or decoding failures at the model-facing ABI boundary.
///
/// # Examples
///
/// ```
/// use harness::actions::ActionKind;
/// use harness::model::{ActionPresentation, ModelSurfaceError};
///
/// let error = ModelSurfaceError::PresentationMismatch {
///     action_kind: ActionKind::Read,
///     expected: ActionPresentation::TypedShell,
///     actual: ActionPresentation::StructuredJson,
/// };
/// assert!(error.to_string().contains("Read"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSurfaceError {
    /// Wraps a structured JSON compilation or decoding failure.
    StructuredJson {
        /// Stores the exact codec failure.
        error: StructuredJsonError,
    },
    /// Wraps a typed shell compilation or decoding failure.
    TypedShell {
        /// Stores the exact codec failure.
        error: TypedShellError,
    },
    /// Reports a valid action emitted through the wrong profile presentation.
    PresentationMismatch {
        /// Identifies the canonical operation recovered from the model output.
        action_kind: ActionKind,
        /// Stores the presentation selected by the resolved profile.
        expected: ActionPresentation,
        /// Stores the presentation supplied by the model adapter.
        actual: ActionPresentation,
    },
}

impl fmt::Display for ModelSurfaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StructuredJson { error } => write!(formatter, "invalid structured JSON: {error}"),
            Self::TypedShell { error } => write!(formatter, "invalid typed shell: {error}"),
            Self::PresentationMismatch {
                action_kind,
                expected,
                actual,
            } => {
                write!(
                    formatter,
                    "action {action_kind:?} requires {expected:?}, not {actual:?}"
                )
            }
        }
    }
}

impl Error for ModelSurfaceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::StructuredJson { error } => Some(error),
            Self::TypedShell { error } => Some(error),
            Self::PresentationMismatch {
                action_kind: _action_kind,
                expected: _expected,
                actual: _actual,
            } => None,
        }
    }
}

/// Holds the codecs selected by one resolved action-surface profile.
///
/// # Examples
///
/// ```
/// use harness::contract::build_action_contract;
/// use harness::knowledge::KnowledgeState;
/// use harness::model::{
///     ActionSurfaceProfile, CompiledActionSurface, CompiledModelSurface, ModelProfile,
///     ProfileIdentity,
/// };
///
/// let profile = ModelProfile::new(
///     ProfileIdentity::new("generic-tools"),
///     ActionSurfaceProfile::StructuredJson,
/// );
/// let contract = build_action_contract(&KnowledgeState::default());
/// let surface = CompiledModelSurface::new(&profile, &contract).unwrap();
/// assert!(matches!(
///     surface.action_surface(),
///     CompiledActionSurface::StructuredJson { .. }
/// ));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledActionSurface {
    /// Uses structured JSON for every action.
    StructuredJson {
        /// Stores the turn-pinned structured JSON codec.
        codec: StructuredJsonCodec,
    },
    /// Uses typed shell for read/search/tests alongside structured JSON actions.
    HybridTypedShell {
        /// Stores the turn-pinned typed shell command codec.
        typed_shell: TypedShellCodec,
        /// Stores the turn-pinned structured codec for edit and finish actions.
        structured_json: StructuredJsonCodec,
    },
}

/// Compiles one semantic contract into a resolved model-facing action ABI.
///
/// # Examples
///
/// ```
/// use harness::contract::build_action_contract;
/// use harness::knowledge::KnowledgeState;
/// use harness::model::{
///     ActionSurfaceProfile, CompiledModelSurface, ModelProfile, ProfileIdentity,
/// };
///
/// let profile = ModelProfile::new(
///     ProfileIdentity::new("generic-tools"),
///     ActionSurfaceProfile::StructuredJson,
/// );
/// let contract = build_action_contract(&KnowledgeState::default());
/// let surface = CompiledModelSurface::new(&profile, &contract).unwrap();
/// assert_eq!(surface.profile(), &profile);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledModelSurface {
    profile: ModelProfile,
    contract: ActionContract,
    action_surface: CompiledActionSurface,
}

impl CompiledModelSurface {
    /// Resolves the profile into codecs pinned to one exact turn contract.
    ///
    /// # Errors
    ///
    /// Returns a typed surface error when the selected codec cannot resolve
    /// the authoritative labels present in the semantic contract.
    pub fn new(
        profile: &ModelProfile,
        contract: &ActionContract,
    ) -> Result<Self, ModelSurfaceError> {
        let action_surface = match profile.action_surface() {
            ActionSurfaceProfile::StructuredJson => CompiledActionSurface::StructuredJson {
                codec: StructuredJsonCodec::new(contract),
            },
            ActionSurfaceProfile::HybridTypedShell => {
                let typed_shell = TypedShellCodec::new(contract)
                    .map_err(|error| ModelSurfaceError::TypedShell { error })?;
                CompiledActionSurface::HybridTypedShell {
                    typed_shell,
                    structured_json: StructuredJsonCodec::new(contract),
                }
            }
        };
        Ok(Self {
            profile: profile.clone(),
            contract: contract.clone(),
            action_surface,
        })
    }

    /// Returns the resolved profile compiled for this exact turn.
    #[must_use]
    pub const fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    /// Returns the model-independent semantic contract for this turn.
    #[must_use]
    pub const fn contract(&self) -> &ActionContract {
        &self.contract
    }

    /// Returns the exact codecs selected by the profile.
    #[must_use]
    pub const fn action_surface(&self) -> &CompiledActionSurface {
        &self.action_surface
    }

    /// Lowers one explicitly identified model presentation to a canonical action.
    ///
    /// The selected codec and every label resolver are pinned to this surface's
    /// exact contract snapshot. The resolved profile must also select the given
    /// presentation for the decoded action kind.
    ///
    /// # Errors
    ///
    /// Returns a syntax, runtime-domain, or presentation mismatch error before
    /// any action can cross the executor boundary.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::actions::{Action, Finish, FinishStatus};
    /// use harness::contract::build_action_contract;
    /// use harness::knowledge::KnowledgeState;
    /// use harness::model::{
    ///     ActionPresentation, ActionSurfaceProfile, CompiledModelSurface, ModelProfile,
    ///     ProfileIdentity,
    /// };
    ///
    /// let profile = ModelProfile::new(
    ///     ProfileIdentity::new("generic-tools"),
    ///     ActionSurfaceProfile::StructuredJson,
    /// );
    /// let contract = build_action_contract(&KnowledgeState::default());
    /// let surface = CompiledModelSurface::new(&profile, &contract).unwrap();
    /// let output = r#"{"tool":"finish","arguments":{"status":"blocked","summary":"Blocked."}}"#;
    /// assert_eq!(
    ///     surface.lower(ActionPresentation::StructuredJson, output),
    ///     Ok(Action::Finish(Finish::new(FinishStatus::Blocked, "Blocked."))),
    /// );
    /// ```
    pub fn lower(
        &self,
        presentation: ActionPresentation,
        output: &str,
    ) -> Result<Action, ModelSurfaceError> {
        let action = match presentation {
            ActionPresentation::StructuredJson => self.lower_structured_json(output)?,
            ActionPresentation::TypedShell => self.lower_typed_shell(output)?,
        };
        let expected = self
            .profile
            .action_surface()
            .presentation_for(action.kind());
        if expected != presentation {
            return Err(ModelSurfaceError::PresentationMismatch {
                action_kind: action.kind(),
                expected,
                actual: presentation,
            });
        }
        Ok(action)
    }

    fn lower_structured_json(&self, output: &str) -> Result<Action, ModelSurfaceError> {
        let result = match &self.action_surface {
            CompiledActionSurface::StructuredJson { codec } => codec.decode(output),
            CompiledActionSurface::HybridTypedShell {
                typed_shell: _typed_shell,
                structured_json,
            } => structured_json.decode(output),
        };
        result.map_err(|error| ModelSurfaceError::StructuredJson { error })
    }

    fn lower_typed_shell(&self, output: &str) -> Result<Action, ModelSurfaceError> {
        let result = match &self.action_surface {
            CompiledActionSurface::StructuredJson { codec: _codec } => {
                let codec = TypedShellCodec::new(&self.contract)
                    .map_err(|error| ModelSurfaceError::TypedShell { error })?;
                codec.decode(output)
            }
            CompiledActionSurface::HybridTypedShell {
                typed_shell,
                structured_json: _structured_json,
            } => typed_shell.decode(output),
        };
        result.map_err(|error| ModelSurfaceError::TypedShell { error })
    }
}

/// Reports failures while requesting one typed action from a model adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelError {
    /// Reports that a deterministic scripted model has no action left to return.
    ScriptExhausted,
    /// Reports a future model integration that has not been selected.
    Unsupported {
        /// Names the missing model integration.
        integration: &'static str,
    },
}

impl fmt::Display for ModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScriptExhausted => formatter.write_str("scripted model exhausted its actions"),
            Self::Unsupported { integration } => {
                write!(formatter, "unsupported model integration: {integration}")
            }
        }
    }
}

impl Error for ModelError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ScriptExhausted => None,
            Self::Unsupported {
                integration: _integration,
            } => None,
        }
    }
}

/// Generates exactly one raw or trusted canonical result under one constraint.
pub trait Model<Constraint> {
    /// Produces one generation for the current model-visible context.
    ///
    /// # Errors
    ///
    /// Returns a model adapter error when no action can be produced.
    fn generate(
        &mut self,
        context: &ModelContext,
        constraint: &Constraint,
    ) -> Result<ModelGeneration, ModelError>;
}

/// Returns predefined actions while retaining lossy contexts for assertions.
#[derive(Debug, Clone)]
pub struct ScriptedModel {
    actions: VecDeque<Action>,
    contexts: Vec<ModelContext>,
}

impl ScriptedModel {
    /// Creates a deterministic model from actions returned in insertion order.
    #[must_use]
    pub fn new(actions: Vec<Action>) -> Self {
        Self {
            actions: actions.into(),
            contexts: Vec::new(),
        }
    }

    /// Returns every model-visible context supplied, including failed calls.
    #[must_use]
    pub fn contexts(&self) -> &[ModelContext] {
        &self.contexts
    }
}

impl<Constraint> Model<Constraint> for ScriptedModel {
    fn generate(
        &mut self,
        context: &ModelContext,
        _constraint: &Constraint,
    ) -> Result<ModelGeneration, ModelError> {
        self.contexts.push(context.clone());
        self.actions
            .pop_front()
            .map(ModelGeneration::Canonical)
            .ok_or(ModelError::ScriptExhausted)
    }
}
