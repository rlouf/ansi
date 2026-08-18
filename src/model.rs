//! Defines the synchronous one-action model boundary and a deterministic fake.

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::actions::{Action, ActionKind, Edit, Finish, FinishStatus, Read, RunTests, Search};
use crate::compiler::{CompiledConstraint, UnconstrainedConstraint};
use crate::context::{ContextConfig, ModelContext};
use crate::contract::{EffectiveActionContract, StringDomain};
use crate::conversation::{AssistantMessage, Conversation, ConversationMessage, ToolCall};
use crate::types::{FileRef, Revision, TestRef};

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

/// Records model-request wall time measured by the provider adapter.
///
/// # Examples
///
/// ```
/// use harness::model::ModelTiming;
///
/// let timing = ModelTiming {
///     wall_time_millis: 42,
/// };
/// assert_eq!(timing.wall_time_millis, 42);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelTiming {
    /// Stores elapsed request time in milliseconds.
    pub wall_time_millis: u64,
}

/// Preserves one provider-native function call before semantic lowering.
///
/// The name and argument JSON remain untrusted model output. Only an exact-turn
/// surface may resolve their human-readable labels into typed references.
///
/// # Examples
///
/// ```
/// use harness::model::SurfaceCall;
///
/// let call = SurfaceCall {
///     name: "read".to_owned(),
///     arguments_json: r#"{"file":"src/lib.rs"}"#.to_owned(),
///     call_id: Some("call_1".to_owned()),
/// };
/// assert_eq!(call.name, "read");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceCall {
    /// Stores the exact provider-emitted function name.
    pub name: String,
    /// Stores the exact provider-emitted JSON argument document.
    pub arguments_json: String,
    /// Stores an optional provider call identifier for trace correlation.
    pub call_id: Option<String>,
}

/// Distinguishes text languages from provider-native structured calls.
///
/// # Examples
///
/// ```
/// use harness::model::{ActionPresentation, ModelEmission};
///
/// let emission = ModelEmission::Text {
///     presentation: ActionPresentation::TypedShell,
///     text: "cat src/lib.rs".to_owned(),
/// };
/// let ModelEmission::Text { text, .. } = emission else {
///     panic!("the example should contain text");
/// };
/// assert_eq!(text, "cat src/lib.rs");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelEmission {
    /// Preserves text plus the profile language in which it was emitted.
    Text {
        /// Identifies the surface language used by the emitted text.
        presentation: ActionPresentation,
        /// Stores the exact text emitted by the model.
        text: String,
    },
    /// Preserves one provider-native function call without semantic interpretation.
    Call(SurfaceCall),
}

/// Preserves one raw model emission before semantic lowering.
///
/// Provider usage and timing are metadata. They cannot affect how the exact
/// turn surface interprets [`ModelEmission`].
///
/// # Examples
///
/// ```
/// use harness::model::{ActionPresentation, ModelEmission, ModelOutput};
///
/// let output = ModelOutput {
///     emission: ModelEmission::Text {
///         presentation: ActionPresentation::TypedShell,
///         text: "cat src/lib.rs".to_owned(),
///     },
///     usage: None,
///     timing: None,
/// };
/// let ModelEmission::Text { text, .. } = output.emission else {
///     panic!("the example should contain text");
/// };
/// assert_eq!(text, "cat src/lib.rs");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOutput {
    /// Stores the exact untrusted provider emission.
    pub emission: ModelEmission,
    /// Stores provider usage when the adapter can establish it.
    pub usage: Option<ModelUsage>,
    /// Stores provider-request timing when the adapter can establish it.
    pub timing: Option<ModelTiming>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// Encodes canonical tagged JSON against one owned effective turn contract.
///
/// The codec accepts only the exact serialization emitted by the harness. This
/// gives model adapters one unambiguous document while the semantic contract
/// remains the authority over runtime values.
///
/// # Examples
///
/// ```
/// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
/// use harness::knowledge::KnowledgeState;
/// use harness::model::StructuredJsonCodec;
///
/// let semantic = build_action_contract(&KnowledgeState::default());
/// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
///     .unwrap().effective;
/// let codec = StructuredJsonCodec::new(&contract);
/// assert!(codec.decode("{}").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredJsonCodec {
    contract: EffectiveActionContract,
}

impl StructuredJsonCodec {
    /// Creates a codec pinned to one exact effective action contract.
    #[must_use]
    pub fn new(contract: &EffectiveActionContract) -> Self {
        Self {
            contract: contract.clone(),
        }
    }

    /// Returns the effective contract owned by this turn codec.
    #[must_use]
    pub const fn contract(&self) -> &EffectiveActionContract {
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
/// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
/// use harness::knowledge::KnowledgeState;
/// use harness::model::TypedShellCodec;
///
/// let semantic = build_action_contract(&KnowledgeState::default());
/// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
///     .unwrap().effective;
/// let codec = TypedShellCodec::new(&contract).unwrap();
/// assert!(codec.decode("cat missing.rs").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedShellCodec {
    contract: EffectiveActionContract,
    files_by_label: BTreeMap<String, FileRef>,
    tests_by_label: BTreeMap<String, TestRef>,
}

impl TypedShellCodec {
    /// Creates an owned resolver for one exact effective action contract.
    ///
    /// # Errors
    ///
    /// Returns a typed error when a runtime-domain reference has no label or
    /// when multiple references have the same model-facing label.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
    /// use harness::knowledge::KnowledgeState;
    /// use harness::model::TypedShellCodec;
    ///
    /// let semantic = build_action_contract(&KnowledgeState::default());
    /// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
    ///     .unwrap().effective;
    /// assert!(TypedShellCodec::new(&contract).is_ok());
    /// ```
    pub fn new(contract: &EffectiveActionContract) -> Result<Self, TypedShellError> {
        let mut files_by_label = BTreeMap::new();
        if let Some(read) = &contract.read {
            for file in &read.files {
                let Some(label) = read.labels.get(file) else {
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
        }

        let mut tests_by_label = BTreeMap::new();
        if let Some(run_tests) = &contract.run_tests {
            for test in &run_tests.tests {
                let Some(label) = run_tests.labels.get(test) else {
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
    /// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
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
    /// let semantic = build_action_contract(&state);
    /// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
    ///     .unwrap().effective;
    /// let codec = TypedShellCodec::new(&contract).unwrap();
    /// assert_eq!(codec.encode(&Action::Search(Search::new("retry"))).unwrap(), "rg retry");
    /// ```
    pub fn encode(&self, action: &Action) -> Result<String, TypedShellError> {
        match action {
            Action::Read(read) => {
                self.ensure_allowed(action)?;
                let Some(domain) = &self.contract.read else {
                    return Err(TypedShellError::ContractViolation {
                        action: action.clone(),
                    });
                };
                let Some(label) = domain.labels.get(&read.file) else {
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
                    let Some(domain) = &self.contract.run_tests else {
                        return Err(TypedShellError::ContractViolation {
                            action: action.clone(),
                        });
                    };
                    let Some(label) = domain.labels.get(test) else {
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
    /// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
    /// use harness::knowledge::KnowledgeState;
    /// use harness::model::{TypedShellCodec, TypedShellError};
    ///
    /// let semantic = build_action_contract(&KnowledgeState::default());
    /// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
    ///     .unwrap().effective;
    /// let codec = TypedShellCodec::new(&contract).unwrap();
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

/// Reports why a provider-native call could not become one typed action.
///
/// # Examples
///
/// ```
/// use harness::model::SurfaceCallError;
///
/// let error = SurfaceCallError::UnknownFileLabel {
///     label: "src/missing.rs".to_owned(),
/// };
/// assert!(error.to_string().contains("src/missing.rs"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceCallError {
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
    /// Reports a function name outside the canonical action algebra.
    UnknownAction {
        /// Stores the provider-emitted function name.
        name: String,
    },
    /// Reports arguments that do not match the selected action shape.
    MalformedArguments {
        /// Stores the canonical action name whose arguments were invalid.
        action: String,
        /// Stores the JSON parser failure without making it authoritative.
        message: String,
    },
    /// Reports a decoded action rejected by the exact semantic turn contract.
    ContractViolation {
        /// Stores the typed action that failed defensive validation.
        action: Action,
    },
}

impl fmt::Display for SurfaceCallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingFileLabel { file } => {
                write!(formatter, "readable file {file} has no surface label")
            }
            Self::MissingTestLabel { test } => {
                write!(formatter, "runnable test {test} has no surface label")
            }
            Self::AmbiguousFileLabel { label } => {
                write!(formatter, "file label is ambiguous: {label}")
            }
            Self::AmbiguousTestLabel { label } => {
                write!(formatter, "test label is ambiguous: {label}")
            }
            Self::UnknownFileLabel { label } => {
                write!(formatter, "unknown file label: {label}")
            }
            Self::UnknownTestLabel { label } => {
                write!(formatter, "unknown test label: {label}")
            }
            Self::UnknownAction { name } => write!(formatter, "unknown action name: {name}"),
            Self::MalformedArguments { action, message } => {
                write!(formatter, "malformed {action} arguments: {message}")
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

impl Error for SurfaceCallError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SurfaceCallCodec {
    contract: EffectiveActionContract,
    files_by_label: BTreeMap<String, FileRef>,
    tests_by_label: BTreeMap<String, TestRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadCallArguments {
    file: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchCallArguments {
    query: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditCallArguments {
    file: String,
    base_revision: String,
    search: String,
    replacement: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunTestsCallArguments {
    tests: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishCallArguments {
    status: FinishStatus,
    summary: String,
}

impl SurfaceCallCodec {
    fn new(contract: &EffectiveActionContract) -> Result<Self, SurfaceCallError> {
        let mut files_by_label = BTreeMap::new();
        if let Some(read) = &contract.read {
            for file in &read.files {
                let Some(label) = read.labels.get(file) else {
                    return Err(SurfaceCallError::MissingFileLabel { file: *file });
                };
                insert_surface_file_label(&mut files_by_label, *file, label.as_str())?;
            }
        }
        if let Some(edit) = &contract.edit {
            for file in edit.files.keys() {
                let Some(label) = edit.labels.get(file) else {
                    return Err(SurfaceCallError::MissingFileLabel { file: *file });
                };
                insert_surface_file_label(&mut files_by_label, *file, label.as_str())?;
            }
        }

        let mut tests_by_label = BTreeMap::new();
        if let Some(run_tests) = &contract.run_tests {
            for test in &run_tests.tests {
                let Some(label) = run_tests.labels.get(test) else {
                    return Err(SurfaceCallError::MissingTestLabel { test: *test });
                };
                let Some(existing) = tests_by_label.insert(label.clone(), *test) else {
                    continue;
                };
                if existing != *test {
                    return Err(SurfaceCallError::AmbiguousTestLabel {
                        label: label.clone(),
                    });
                }
            }
        }

        Ok(Self {
            contract: contract.clone(),
            files_by_label,
            tests_by_label,
        })
    }

    fn decode(&self, call: &SurfaceCall) -> Result<Action, SurfaceCallError> {
        let action = match call.name.as_str() {
            "read" => self.decode_read(call)?,
            "search" => self.decode_search(call)?,
            "edit" => self.decode_edit(call)?,
            "run_tests" => self.decode_tests(call)?,
            "finish" => self.decode_finish(call)?,
            name => {
                return Err(SurfaceCallError::UnknownAction {
                    name: name.to_owned(),
                });
            }
        };
        self.ensure_allowed(&action)?;
        Ok(action)
    }

    fn decode_read(&self, call: &SurfaceCall) -> Result<Action, SurfaceCallError> {
        let ReadCallArguments { file } = self.arguments(call)?;
        let Some(file) = self.files_by_label.get(&file) else {
            return Err(SurfaceCallError::UnknownFileLabel { label: file });
        };
        Ok(Action::Read(Read::new(*file)))
    }

    fn decode_search(&self, call: &SurfaceCall) -> Result<Action, SurfaceCallError> {
        let SearchCallArguments { query } = self.arguments(call)?;
        Ok(Action::Search(Search::new(query)))
    }

    fn decode_edit(&self, call: &SurfaceCall) -> Result<Action, SurfaceCallError> {
        let EditCallArguments {
            file,
            base_revision,
            search,
            replacement,
        } = self.arguments(call)?;
        let Some(file) = self.files_by_label.get(&file) else {
            return Err(SurfaceCallError::UnknownFileLabel { label: file });
        };
        Ok(Action::Edit(Edit::new(
            *file,
            Revision::new(base_revision),
            search,
            replacement,
        )))
    }

    fn decode_tests(&self, call: &SurfaceCall) -> Result<Action, SurfaceCallError> {
        let RunTestsCallArguments { tests } = self.arguments(call)?;
        let mut resolved = Vec::new();
        for label in tests {
            let Some(test) = self.tests_by_label.get(&label) else {
                return Err(SurfaceCallError::UnknownTestLabel { label });
            };
            resolved.push(*test);
        }
        Ok(Action::RunTests(RunTests::new(resolved)))
    }

    fn decode_finish(&self, call: &SurfaceCall) -> Result<Action, SurfaceCallError> {
        let FinishCallArguments { status, summary } = self.arguments(call)?;
        Ok(Action::Finish(Finish::new(status, summary)))
    }

    fn arguments<T>(&self, call: &SurfaceCall) -> Result<T, SurfaceCallError>
    where
        T: DeserializeOwned,
    {
        serde_json::from_str(&call.arguments_json).map_err(|error| {
            SurfaceCallError::MalformedArguments {
                action: call.name.clone(),
                message: error.to_string(),
            }
        })
    }

    fn ensure_allowed(&self, action: &Action) -> Result<(), SurfaceCallError> {
        if self.contract.allows(action) {
            return Ok(());
        }
        Err(SurfaceCallError::ContractViolation {
            action: action.clone(),
        })
    }
}

fn insert_surface_file_label(
    files_by_label: &mut BTreeMap<String, FileRef>,
    file: FileRef,
    label: &str,
) -> Result<(), SurfaceCallError> {
    let label = label.to_owned();
    let Some(existing) = files_by_label.insert(label.clone(), file) else {
        return Ok(());
    };
    if existing == file {
        return Ok(());
    }
    Err(SurfaceCallError::AmbiguousFileLabel { label })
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
    /// Wraps a provider-native function-call compilation or decoding failure.
    SurfaceCall {
        /// Stores the exact call codec failure.
        error: SurfaceCallError,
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
            Self::SurfaceCall { error } => write!(formatter, "invalid surface call: {error}"),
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
            Self::SurfaceCall { error } => Some(error),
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
/// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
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
/// let semantic = build_action_contract(&KnowledgeState::default());
/// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
///     .unwrap().effective;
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
        typed_shell: Box<TypedShellCodec>,
        /// Stores the turn-pinned structured codec for edit and finish actions.
        structured_json: StructuredJsonCodec,
    },
}

/// Compiles one effective contract into a resolved model-facing action ABI.
///
/// # Examples
///
/// ```
/// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
/// use harness::knowledge::KnowledgeState;
/// use harness::model::{
///     ActionSurfaceProfile, CompiledModelSurface, ModelProfile, ProfileIdentity,
/// };
///
/// let profile = ModelProfile::new(
///     ProfileIdentity::new("generic-tools"),
///     ActionSurfaceProfile::StructuredJson,
/// );
/// let semantic = build_action_contract(&KnowledgeState::default());
/// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
///     .unwrap().effective;
/// let surface = CompiledModelSurface::new(&profile, &contract).unwrap();
/// assert_eq!(surface.profile(), &profile);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledModelSurface {
    profile: ModelProfile,
    contract: EffectiveActionContract,
    action_surface: CompiledActionSurface,
    surface_call: SurfaceCallCodec,
}

impl CompiledModelSurface {
    /// Resolves the profile into codecs pinned to one exact turn contract.
    ///
    /// # Errors
    ///
    /// Returns a typed surface error when the selected codec cannot resolve
    /// the authoritative labels present in the effective contract.
    pub fn new(
        profile: &ModelProfile,
        contract: &EffectiveActionContract,
    ) -> Result<Self, ModelSurfaceError> {
        let action_surface = match profile.action_surface() {
            ActionSurfaceProfile::StructuredJson => CompiledActionSurface::StructuredJson {
                codec: StructuredJsonCodec::new(contract),
            },
            ActionSurfaceProfile::HybridTypedShell => {
                let typed_shell = TypedShellCodec::new(contract)
                    .map_err(|error| ModelSurfaceError::TypedShell { error })?;
                CompiledActionSurface::HybridTypedShell {
                    typed_shell: Box::new(typed_shell),
                    structured_json: StructuredJsonCodec::new(contract),
                }
            }
        };
        let surface_call = SurfaceCallCodec::new(contract)
            .map_err(|error| ModelSurfaceError::SurfaceCall { error })?;
        Ok(Self {
            profile: profile.clone(),
            contract: contract.clone(),
            action_surface,
            surface_call,
        })
    }

    /// Returns the resolved profile compiled for this exact turn.
    #[must_use]
    pub const fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    /// Returns the model-independent effective contract for this turn.
    #[must_use]
    pub const fn contract(&self) -> &EffectiveActionContract {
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
    /// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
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
    /// let semantic = build_action_contract(&KnowledgeState::default());
    /// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
    ///     .unwrap().effective;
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

    /// Lowers one exact raw model emission to a canonical action.
    ///
    /// Text and provider-native calls converge here before independent contract
    /// validation and executor dispatch. Provider call IDs and model metadata
    /// cannot affect the resulting action.
    ///
    /// # Errors
    ///
    /// Returns a syntax, label-resolution, runtime-domain, or presentation
    /// mismatch error from this exact compiled turn.
    ///
    /// # Examples
    ///
    /// ```
    /// use harness::actions::{Action, Finish, FinishStatus};
    /// use harness::contract::{ActionSpaceRefinement, build_action_contract, resolve_refinement};
    /// use harness::knowledge::KnowledgeState;
    /// use harness::model::{
    ///     ActionSurfaceProfile, CompiledModelSurface, ModelEmission, ModelOutput,
    ///     ModelProfile, ProfileIdentity, SurfaceCall,
    /// };
    ///
    /// let profile = ModelProfile::new(
    ///     ProfileIdentity::new("generic-tools"),
    ///     ActionSurfaceProfile::StructuredJson,
    /// );
    /// let semantic = build_action_contract(&KnowledgeState::default());
    /// let contract = resolve_refinement(&semantic, &ActionSpaceRefinement::default())
    ///     .unwrap().effective;
    /// let surface = CompiledModelSurface::new(&profile, &contract).unwrap();
    /// let output = ModelOutput {
    ///     emission: ModelEmission::Call(SurfaceCall {
    ///         name: "finish".to_owned(),
    ///         arguments_json: r#"{"status":"blocked","summary":"Blocked."}"#.to_owned(),
    ///         call_id: None,
    ///     }),
    ///     usage: None,
    ///     timing: None,
    /// };
    /// assert_eq!(
    ///     surface.lower_output(&output),
    ///     Ok(Action::Finish(Finish::new(FinishStatus::Blocked, "Blocked."))),
    /// );
    /// ```
    pub fn lower_output(&self, output: &ModelOutput) -> Result<Action, ModelSurfaceError> {
        match &output.emission {
            ModelEmission::Text { presentation, text } => self.lower(*presentation, text),
            ModelEmission::Call(call) => self.lower_call(call),
        }
    }

    fn lower_call(&self, call: &SurfaceCall) -> Result<Action, ModelSurfaceError> {
        let action = self
            .surface_call
            .decode(call)
            .map_err(|error| ModelSurfaceError::SurfaceCall { error })?;
        let expected = self
            .profile
            .action_surface()
            .presentation_for(action.kind());
        if expected != ActionPresentation::StructuredJson {
            return Err(ModelSurfaceError::PresentationMismatch {
                action_kind: action.kind(),
                expected,
                actual: ActionPresentation::StructuredJson,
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

const DEFAULT_OPENAI_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_OPENAI_RESPONSE_LIMIT: u64 = 1_048_576;

/// Reports invalid configuration before an HTTP model request can begin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelConfigError {
    /// Reports a base URL that cannot identify an HTTP or HTTPS server.
    InvalidBaseUrl {
        /// Stores the rejected value for configuration diagnostics.
        value: String,
    },
    /// Reports a missing model identifier.
    EmptyModel,
    /// Reports a bearer token that cannot safely become one HTTP header value.
    InvalidBearerToken,
}

impl fmt::Display for ModelConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBaseUrl { value } => {
                write!(formatter, "invalid OpenAI-compatible base URL: {value}")
            }
            Self::EmptyModel => formatter.write_str("model identifier cannot be empty"),
            Self::InvalidBearerToken => formatter.write_str("invalid bearer token"),
        }
    }
}

impl Error for ModelConfigError {}

/// Holds an optional bearer credential without exposing it through `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct BearerToken(String);

impl BearerToken {
    /// Validates one token before it can enter an HTTP authorization header.
    ///
    /// # Errors
    ///
    /// Returns [`ModelConfigError::InvalidBearerToken`] for empty tokens or
    /// tokens containing whitespace or control characters.
    pub fn new(value: impl Into<String>) -> Result<Self, ModelConfigError> {
        let value = value.into();
        if value.is_empty() || value.chars().any(char::is_whitespace) {
            return Err(ModelConfigError::InvalidBearerToken);
        }
        Ok(Self(value))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BearerToken([REDACTED])")
    }
}

/// Configures one synchronous OpenAI-compatible Chat Completions adapter.
///
/// The base URL is kept separate from the fixed `/chat/completions` operation
/// so local servers can expose the conventional `/v1` API root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiChatCompletionsConfig {
    endpoint: String,
    model: String,
    system_prompt: String,
    bearer_token: Option<BearerToken>,
    timeout: Duration,
    response_body_limit: u64,
}

impl OpenAiChatCompletionsConfig {
    /// Creates configuration from an OpenAI-compatible API base URL and model.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the URL is not HTTP(S) or the model is empty.
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, ModelConfigError> {
        let base_url = base_url.into();
        let model = model.into();
        if model.trim().is_empty() {
            return Err(ModelConfigError::EmptyModel);
        }
        let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let uri = endpoint.parse::<ureq::http::Uri>().map_err(|_error| {
            ModelConfigError::InvalidBaseUrl {
                value: base_url.clone(),
            }
        })?;
        let valid_scheme = matches!(uri.scheme_str(), Some("http" | "https"));
        if !valid_scheme || uri.authority().is_none() || base_url.contains(['?', '#']) {
            return Err(ModelConfigError::InvalidBaseUrl { value: base_url });
        }
        Ok(Self {
            endpoint,
            model,
            system_prompt: String::from(
                "Choose exactly one function call that advances the coding task.",
            ),
            bearer_token: None,
            timeout: DEFAULT_OPENAI_TIMEOUT,
            response_body_limit: DEFAULT_OPENAI_RESPONSE_LIMIT,
        })
    }

    /// Replaces the system instruction without changing harness semantics.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    /// Adds bearer authentication for servers that require it.
    #[must_use]
    pub fn with_bearer_token(mut self, token: BearerToken) -> Self {
        self.bearer_token = Some(token);
        self
    }

    /// Replaces the complete request deadline.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Replaces the maximum accepted response body size in bytes.
    #[must_use]
    pub const fn with_response_body_limit(mut self, limit: u64) -> Self {
        self.response_body_limit = limit;
        self
    }

    /// Returns the concrete Chat Completions endpoint derived from the base URL.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Returns the exact model identifier sent to the compatible server.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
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
    /// Reports a profile that cannot be represented by native function calls.
    UnsupportedActionSurface {
        /// Stores the unsupported profile selection.
        surface: ActionSurfaceProfile,
    },
    /// Reports a request or response transport failure.
    Transport {
        /// Stores the provider-library failure without changing its meaning.
        message: String,
    },
    /// Reports a non-success HTTP response with bounded provider detail.
    HttpStatus {
        /// Stores the returned HTTP status code.
        status: u16,
        /// Stores a provider request identifier when one was returned.
        request_id: Option<String>,
        /// Stores bounded provider error detail.
        message: String,
    },
    /// Reports a response body larger than the configured safety bound.
    ResponseTooLarge {
        /// Stores the configured maximum body size.
        limit: u64,
    },
    /// Reports provider JSON that does not match the compatible response shape.
    MalformedResponse {
        /// Stores the deserialization failure.
        message: String,
    },
    /// Reports a valid response document that does not contain exactly one call.
    InvalidResponse {
        /// Describes the violated one-action response invariant.
        message: String,
    },
}

impl fmt::Display for ModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScriptExhausted => formatter.write_str("scripted model exhausted its actions"),
            Self::Unsupported { integration } => {
                write!(formatter, "unsupported model integration: {integration}")
            }
            Self::UnsupportedActionSurface { surface } => {
                write!(formatter, "unsupported OpenAI action surface: {surface:?}")
            }
            Self::Transport { message } => write!(formatter, "model transport failed: {message}"),
            Self::HttpStatus {
                status,
                request_id,
                message,
            } => {
                write!(formatter, "model endpoint returned HTTP {status}")?;
                if let Some(request_id) = request_id {
                    write!(formatter, " ({request_id})")?;
                }
                write!(formatter, ": {message}")
            }
            Self::ResponseTooLarge { limit } => {
                write!(formatter, "model response exceeded {limit} bytes")
            }
            Self::MalformedResponse { message } => {
                write!(formatter, "malformed model response: {message}")
            }
            Self::InvalidResponse { message } => {
                write!(formatter, "invalid model response: {message}")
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
            Self::UnsupportedActionSurface { surface: _surface } => None,
            Self::Transport { message: _message } => None,
            Self::HttpStatus {
                status: _status,
                request_id: _request_id,
                message: _message,
            } => None,
            Self::ResponseTooLarge { limit: _limit } => None,
            Self::MalformedResponse { message: _message } => None,
            Self::InvalidResponse { message: _message } => None,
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

/// Describes one provider-visible function tool for a conversation model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelToolDefinition {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

impl ModelToolDefinition {
    /// Creates one function definition from its JSON Schema parameters.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }

    /// Returns the exact provider-visible function name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the provider-visible function description.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Returns the JSON Schema for the function arguments.
    #[must_use]
    pub const fn parameters(&self) -> &serde_json::Value {
        &self.parameters
    }
}

/// Preserves one complete assistant turn and its provider metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationModelOutput {
    /// Stores the assistant text and provider-native calls verbatim.
    pub message: AssistantMessage,
    /// Stores provider usage when the adapter can establish it.
    pub usage: Option<ModelUsage>,
    /// Stores provider-request timing when the adapter can establish it.
    pub timing: Option<ModelTiming>,
}

/// Generates a complete assistant turn from an append-only conversation.
pub trait ConversationModel {
    /// Produces one assistant message using the supplied system prompt and tools.
    ///
    /// # Errors
    ///
    /// Returns a model error for transport failures or invalid provider output.
    /// A failed call must not mutate the borrowed conversation.
    fn generate_message(
        &mut self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
    ) -> Result<ConversationModelOutput, ModelError>;
}

/// Calls an OpenAI-compatible Chat Completions endpoint synchronously.
///
/// This adapter owns only transport and provider response validation. It emits
/// an untrusted [`SurfaceCall`]; the compiled turn surface remains responsible
/// for resolving labels and enforcing the authoritative contract.
pub struct OpenAiChatCompletionsModel {
    config: OpenAiChatCompletionsConfig,
    agent: ureq::Agent,
}

impl OpenAiChatCompletionsModel {
    /// Creates a reusable HTTP client from validated adapter configuration.
    #[must_use]
    pub fn new(config: OpenAiChatCompletionsConfig) -> Self {
        let http_config = ureq::config::Config::builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(config.timeout))
            .build();
        Self {
            config,
            agent: ureq::Agent::new_with_config(http_config),
        }
    }

    /// Returns the immutable request configuration used by this adapter.
    #[must_use]
    pub const fn config(&self) -> &OpenAiChatCompletionsConfig {
        &self.config
    }

    fn request(&self, context: &ModelContext, surface: &CompiledModelSurface) -> serde_json::Value {
        let mut messages = Vec::new();
        if !self.config.system_prompt.is_empty() {
            messages.push(serde_json::json!({
                "role": "system",
                "content": self.config.system_prompt,
            }));
        }
        messages.push(serde_json::json!({
            "role": "user",
            "content": context.render(),
        }));
        serde_json::json!({
            "model": self.config.model,
            "messages": messages,
            "tools": openai_function_tools(surface.contract()),
            "tool_choice": "required",
            "parallel_tool_calls": false,
            "n": 1,
            "stream": false,
        })
    }

    fn conversation_request(
        &self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
    ) -> Result<serde_json::Value, ModelError> {
        if !conversation.is_ready_for_model() {
            return Err(ModelError::InvalidResponse {
                message: String::from(
                    "conversation has unresolved tool calls and cannot be sent to the model",
                ),
            });
        }

        let mut messages = Vec::new();
        if !system_prompt.is_empty() {
            messages.push(serde_json::json!({
                "role": "system",
                "content": system_prompt,
            }));
        }
        for message in conversation.messages() {
            messages.push(openai_conversation_message(message));
        }

        let tools = tools
            .iter()
            .map(|tool| {
                openai_function_tool(tool.name(), tool.description(), tool.parameters().clone())
            })
            .collect::<Vec<_>>();
        Ok(serde_json::json!({
            "model": self.config.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "auto",
            "n": 1,
            "stream": false,
        }))
    }

    fn send(
        &self,
        context: &ModelContext,
        surface: &CompiledModelSurface,
    ) -> Result<ModelOutput, ModelError> {
        let request_body = self.request(context, surface);
        let (response, timing) = self.post_chat(&request_body)?;
        let (call, usage) = one_openai_call(response)?;
        Ok(ModelOutput {
            emission: ModelEmission::Call(call),
            usage,
            timing: Some(timing),
        })
    }

    fn send_conversation(
        &self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
    ) -> Result<ConversationModelOutput, ModelError> {
        let request_body = self.conversation_request(system_prompt, conversation, tools)?;
        let (response, timing) = self.post_chat(&request_body)?;
        let (message, usage) = one_openai_message(response)?;
        Ok(ConversationModelOutput {
            message,
            usage,
            timing: Some(timing),
        })
    }

    fn post_chat(
        &self,
        request_body: &serde_json::Value,
    ) -> Result<(OpenAiChatResponse, ModelTiming), ModelError> {
        let started = Instant::now();
        let mut request = self
            .agent
            .post(&self.config.endpoint)
            .header("accept", "application/json");
        if let Some(token) = &self.config.bearer_token {
            request = request.header("authorization", format!("Bearer {}", token.as_str()));
        }
        let mut response =
            request
                .send_json(request_body)
                .map_err(|error| ModelError::Transport {
                    message: error.to_string(),
                })?;
        let status = response.status().as_u16();
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response
            .body_mut()
            .with_config()
            .limit(self.config.response_body_limit)
            .read_to_string()
            .map_err(|error| match error {
                ureq::Error::BodyExceedsLimit(_limit) => ModelError::ResponseTooLarge {
                    limit: self.config.response_body_limit,
                },
                other => ModelError::Transport {
                    message: other.to_string(),
                },
            })?;
        if !(200..300).contains(&status) {
            return Err(ModelError::HttpStatus {
                status,
                request_id,
                message: openai_error_message(&body),
            });
        }
        let response =
            serde_json::from_str(&body).map_err(|error| ModelError::MalformedResponse {
                message: error.to_string(),
            })?;
        let elapsed = started.elapsed();
        let millis = elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
        Ok((
            response,
            ModelTiming {
                wall_time_millis: millis,
            },
        ))
    }
}

impl fmt::Debug for OpenAiChatCompletionsModel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiChatCompletionsModel")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Model<UnconstrainedConstraint> for OpenAiChatCompletionsModel {
    fn generate(
        &mut self,
        context: &ModelContext,
        constraint: &UnconstrainedConstraint,
    ) -> Result<ModelGeneration, ModelError> {
        let surface = constraint.surface().profile().action_surface();
        if surface != ActionSurfaceProfile::StructuredJson {
            return Err(ModelError::UnsupportedActionSurface { surface });
        }
        self.send(context, constraint.surface())
            .map(ModelGeneration::Output)
    }
}

impl ConversationModel for OpenAiChatCompletionsModel {
    fn generate_message(
        &mut self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
    ) -> Result<ConversationModelOutput, ModelError> {
        self.send_conversation(system_prompt, conversation, tools)
    }
}

#[derive(Debug, Deserialize)]
struct OpenAiChatResponse {
    choices: Vec<OpenAiChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    index: u64,
    message: OpenAiMessage,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessage {
    role: Option<String>,
    content: Option<serde_json::Value>,
    refusal: Option<String>,
    tool_calls: Option<Vec<OpenAiToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OpenAiToolCall {
    id: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    function: OpenAiFunctionCall,
}

#[derive(Debug, Deserialize)]
struct OpenAiFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct OpenAiErrorEnvelope {
    error: OpenAiRemoteError,
}

#[derive(Debug, Deserialize)]
struct OpenAiRemoteError {
    message: String,
}

fn one_openai_call(
    response: OpenAiChatResponse,
) -> Result<(SurfaceCall, Option<ModelUsage>), ModelError> {
    let [choice] = response.choices.as_slice() else {
        return Err(ModelError::InvalidResponse {
            message: format!("expected one choice, received {}", response.choices.len()),
        });
    };
    if choice.index != 0 {
        return Err(ModelError::InvalidResponse {
            message: format!("expected choice index 0, received {}", choice.index),
        });
    }
    if choice.finish_reason.as_deref() != Some("tool_calls") {
        return Err(ModelError::InvalidResponse {
            message: format!(
                "expected finish_reason tool_calls, received {:?}",
                choice.finish_reason
            ),
        });
    }
    if has_model_text(choice.message.content.as_ref())
        || choice
            .message
            .refusal
            .as_deref()
            .is_some_and(|value| !value.is_empty())
    {
        return Err(ModelError::InvalidResponse {
            message: String::from("response mixed a function call with assistant text or refusal"),
        });
    }
    let calls = choice.message.tool_calls.as_deref().unwrap_or_default();
    let [call] = calls else {
        return Err(ModelError::InvalidResponse {
            message: format!("expected one function call, received {}", calls.len()),
        });
    };
    if call.kind != "function" {
        return Err(ModelError::InvalidResponse {
            message: format!("unsupported tool call type: {}", call.kind),
        });
    }
    let usage = response.usage.map(|usage| ModelUsage {
        input_tokens: usage.prompt_tokens,
        output_tokens: usage.completion_tokens,
    });
    Ok((
        SurfaceCall {
            name: call.function.name.clone(),
            arguments_json: call.function.arguments.clone(),
            call_id: call.id.clone(),
        },
        usage,
    ))
}

fn one_openai_message(
    response: OpenAiChatResponse,
) -> Result<(AssistantMessage, Option<ModelUsage>), ModelError> {
    let [choice] = response.choices.as_slice() else {
        return Err(ModelError::InvalidResponse {
            message: format!("expected one choice, received {}", response.choices.len()),
        });
    };
    if choice.index != 0 {
        return Err(ModelError::InvalidResponse {
            message: format!("expected choice index 0, received {}", choice.index),
        });
    }
    if choice.message.role.as_deref() != Some("assistant") {
        return Err(ModelError::InvalidResponse {
            message: format!(
                "expected assistant response role, received {:?}",
                choice.message.role
            ),
        });
    }

    let mut content = openai_assistant_text(choice.message.content.as_ref())?;
    if let Some(refusal) = choice
        .message
        .refusal
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        if !content.trim().is_empty() {
            return Err(ModelError::InvalidResponse {
                message: String::from("assistant response contained both text and a refusal"),
            });
        }
        content = refusal.to_owned();
    }

    let provider_calls = choice.message.tool_calls.as_deref().unwrap_or_default();
    let mut calls = Vec::with_capacity(provider_calls.len());
    let mut call_ids = BTreeMap::new();
    for call in provider_calls {
        if call.kind != "function" {
            return Err(ModelError::InvalidResponse {
                message: format!("unsupported tool call type: {}", call.kind),
            });
        }
        let Some(id) = call.id.as_deref().filter(|id| !id.trim().is_empty()) else {
            return Err(ModelError::InvalidResponse {
                message: String::from("assistant tool call is missing a nonempty id"),
            });
        };
        if call.function.name.trim().is_empty() {
            return Err(ModelError::InvalidResponse {
                message: String::from("assistant tool call is missing a nonempty function name"),
            });
        }
        if call_ids.insert(id, ()).is_some() {
            return Err(ModelError::InvalidResponse {
                message: format!("assistant repeated tool call id {id}"),
            });
        }
        calls.push(ToolCall::new(
            id,
            &call.function.name,
            &call.function.arguments,
        ));
    }

    let expected_finish_reason = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    if choice.finish_reason.as_deref() != Some(expected_finish_reason) {
        return Err(ModelError::InvalidResponse {
            message: format!(
                "expected finish_reason {expected_finish_reason}, received {:?}",
                choice.finish_reason
            ),
        });
    }
    if calls.is_empty() && content.trim().is_empty() {
        return Err(ModelError::InvalidResponse {
            message: String::from("terminal assistant response did not contain text"),
        });
    }

    let usage = response.usage.map(|usage| ModelUsage {
        input_tokens: usage.prompt_tokens,
        output_tokens: usage.completion_tokens,
    });
    Ok((AssistantMessage::new(content, calls), usage))
}

fn openai_assistant_text(content: Option<&serde_json::Value>) -> Result<String, ModelError> {
    match content {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(serde_json::Value::String(value)) => Ok(value.clone()),
        Some(other) => Err(ModelError::InvalidResponse {
            message: format!("unsupported assistant content shape: {other}"),
        }),
    }
}

fn openai_conversation_message(message: &ConversationMessage) -> serde_json::Value {
    match message {
        ConversationMessage::User(message) => serde_json::json!({
            "role": "user",
            "content": message.content(),
        }),
        ConversationMessage::Assistant(message) => {
            let mut value = serde_json::Map::new();
            value.insert(
                String::from("role"),
                serde_json::Value::String(String::from("assistant")),
            );
            value.insert(
                String::from("content"),
                if message.content().is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::String(message.content().to_owned())
                },
            );
            if message.has_tool_calls() {
                value.insert(
                    String::from("tool_calls"),
                    serde_json::Value::Array(
                        message
                            .tool_calls()
                            .iter()
                            .map(|call| {
                                serde_json::json!({
                                    "id": call.id(),
                                    "type": "function",
                                    "function": {
                                        "name": call.name(),
                                        "arguments": call.arguments_json(),
                                    }
                                })
                            })
                            .collect(),
                    ),
                );
            }
            serde_json::Value::Object(value)
        }
        ConversationMessage::ToolResult(message) => {
            let content =
                if message.is_error() && !message.content().trim_start().starts_with("Error") {
                    format!("Error: {}", message.content())
                } else {
                    message.content().to_owned()
                };
            serde_json::json!({
                "role": "tool",
                "tool_call_id": message.tool_call_id(),
                "name": message.tool_name(),
                "content": content,
            })
        }
    }
}

fn has_model_text(content: Option<&serde_json::Value>) -> bool {
    match content {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::String(value)) => !value.is_empty(),
        Some(serde_json::Value::Array(values)) => !values.is_empty(),
        Some(_other) => true,
    }
}

fn openai_error_message(body: &str) -> String {
    let message = match serde_json::from_str::<OpenAiErrorEnvelope>(body) {
        Ok(envelope) => envelope.error.message,
        Err(_error) => body.trim().to_owned(),
    };
    bounded_text(&message, 1_024)
}

fn bounded_text(value: &str, maximum_chars: usize) -> String {
    let mut bounded = String::new();
    for character in value.chars().take(maximum_chars) {
        bounded.push(character);
    }
    bounded
}

fn openai_function_tools(contract: &EffectiveActionContract) -> Vec<serde_json::Value> {
    let mut tools = Vec::new();
    if let Some(read) = &contract.read {
        let mut labels = Vec::new();
        for file in &read.files {
            let Some(label) = read.labels.get(file) else {
                continue;
            };
            labels.push(serde_json::Value::String(label.as_str().to_owned()));
        }
        tools.push(openai_function_tool(
            "read",
            "Read one existing workspace file.",
            serde_json::json!({
                "type": "object",
                "properties": {"file": {"type": "string", "enum": labels}},
                "required": ["file"],
                "additionalProperties": false
            }),
        ));
    }
    if let Some(search) = &contract.search {
        tools.push(openai_function_tool(
            "search",
            "Search the current workspace for exact text.",
            serde_json::json!({
                "type": "object",
                "properties": {"query": openai_string_schema(&search.query)},
                "required": ["query"],
                "additionalProperties": false
            }),
        ));
    }
    if let Some(edit) = &contract.edit {
        let mut files = Vec::new();
        let mut revisions = BTreeMap::new();
        for (file, domain) in &edit.files {
            let Some(label) = edit.labels.get(file) else {
                continue;
            };
            files.push(serde_json::Value::String(label.as_str().to_owned()));
            revisions.insert(
                domain.revision.as_str().to_owned(),
                serde_json::Value::String(domain.revision.as_str().to_owned()),
            );
        }
        let mut revisions_values = Vec::new();
        for revision in revisions.into_values() {
            revisions_values.push(revision);
        }
        tools.push(openai_function_tool(
            "edit",
            "Replace one exact span in a file snapshot that is still current.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "file": {"type": "string", "enum": files},
                    "base_revision": {"type": "string", "enum": revisions_values},
                    "search": openai_string_schema(&edit.search),
                    "replacement": openai_string_schema(&edit.replacement)
                },
                "required": ["file", "base_revision", "search", "replacement"],
                "additionalProperties": false
            }),
        ));
    }
    if let Some(run_tests) = &contract.run_tests {
        let mut labels = Vec::new();
        for test in &run_tests.tests {
            let Some(label) = run_tests.labels.get(test) else {
                continue;
            };
            labels.push(serde_json::Value::String(label.clone()));
        }
        tools.push(openai_function_tool(
            "run_tests",
            "Run one or more tests already known to the workspace.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "tests": {
                        "type": "array",
                        "items": {"type": "string", "enum": labels},
                        "minItems": run_tests.min_tests,
                        "maxItems": run_tests.max_tests,
                        "uniqueItems": true
                    }
                },
                "required": ["tests"],
                "additionalProperties": false
            }),
        ));
    }
    if let Some(finish) = &contract.finish {
        let mut statuses = Vec::new();
        for status in &finish.statuses {
            statuses.push(serde_json::Value::String(
                finish_status_name(*status).to_owned(),
            ));
        }
        tools.push(openai_function_tool(
            "finish",
            "Finish the task with a typed status and concise summary.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "status": {
                        "type": "string",
                        "enum": statuses
                    },
                    "summary": openai_string_schema(&finish.summary)
                },
                "required": ["status", "summary"],
                "additionalProperties": false
            }),
        ));
    }
    tools
}

fn openai_string_schema(domain: &StringDomain) -> serde_json::Value {
    let mut schema = serde_json::Map::new();
    schema.insert(
        String::from("type"),
        serde_json::Value::String(String::from("string")),
    );
    schema.insert(
        String::from("minLength"),
        serde_json::Value::from(domain.min_chars),
    );
    if let Some(max_chars) = domain.max_chars {
        schema.insert(
            String::from("maxLength"),
            serde_json::Value::from(max_chars),
        );
    }
    if let Some(values) = &domain.values {
        let mut variants = Vec::new();
        for value in values {
            variants.push(serde_json::Value::String(value.clone()));
        }
        schema.insert(String::from("enum"), serde_json::Value::Array(variants));
    }
    serde_json::Value::Object(schema)
}

const fn finish_status_name(status: FinishStatus) -> &'static str {
    match status {
        FinishStatus::Fixed => "fixed",
        FinishStatus::NoChangeRequired => "no_change_required",
        FinishStatus::Blocked => "blocked",
    }
}

fn openai_function_tool(
    name: &str,
    description: &str,
    parameters: serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters
        }
    })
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

#[cfg(test)]
mod conversation_model_tests {
    use super::*;
    use crate::conversation::ToolResultMessage;

    #[test]
    fn conversation_request_preserves_all_native_roles() {
        let config =
            OpenAiChatCompletionsConfig::new("http://localhost:8080/v1", "test-model").unwrap();
        let model = OpenAiChatCompletionsModel::new(config);
        let mut conversation = Conversation::new("inspect the parser").unwrap();
        conversation
            .push_assistant(AssistantMessage::new(
                "Looking now.",
                vec![ToolCall::new(
                    "call_1",
                    "read",
                    r#"{"file_path":"src/parser.rs"}"#,
                )],
            ))
            .unwrap();
        conversation
            .push_tool_result(ToolResultMessage::error(
                "call_1",
                "read",
                "file does not exist",
            ))
            .unwrap();
        let tools = vec![ModelToolDefinition::new(
            "read",
            "Read a file.",
            serde_json::json!({"type": "object"}),
        )];

        let request = model
            .conversation_request("You are a coding agent.", &conversation, &tools)
            .unwrap();

        assert_eq!(request["tool_choice"], "auto");
        assert!(request.get("parallel_tool_calls").is_none());
        assert_eq!(request["tools"][0]["function"]["name"], "read");
        assert_eq!(request["messages"][0]["role"], "system");
        assert_eq!(request["messages"][1]["role"], "user");
        assert_eq!(request["messages"][2]["role"], "assistant");
        assert_eq!(request["messages"][2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(request["messages"][3]["role"], "tool");
        assert_eq!(request["messages"][3]["tool_call_id"], "call_1");
        assert_eq!(
            request["messages"][3]["content"],
            "Error: file does not exist"
        );
    }

    #[test]
    fn response_accepts_text_with_multiple_tool_calls() {
        let response: OpenAiChatResponse = serde_json::from_value(serde_json::json!({
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "I'll inspect both.",
                    "tool_calls": [
                        {
                            "id": "call_a",
                            "type": "function",
                            "function": {"name": "read", "arguments": "{not yet parsed}"}
                        },
                        {
                            "id": "call_b",
                            "type": "function",
                            "function": {"name": "grep", "arguments": "{}"}
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        }))
        .unwrap();

        let (message, usage) = one_openai_message(response).unwrap();

        assert_eq!(message.content(), "I'll inspect both.");
        assert_eq!(message.tool_calls().len(), 2);
        assert_eq!(message.tool_calls()[0].arguments_json(), "{not yet parsed}");
        assert_eq!(usage.unwrap().output_tokens, 5);
    }

    #[test]
    fn response_accepts_terminal_text_and_rejects_call_protocol_errors() {
        let terminal: OpenAiChatResponse = serde_json::from_value(serde_json::json!({
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Done."},
                "finish_reason": "stop"
            }]
        }))
        .unwrap();
        let (message, _usage) = one_openai_message(terminal).unwrap();
        assert_eq!(message, AssistantMessage::text("Done."));

        let duplicate_ids: OpenAiChatResponse =
            serde_json::from_value(serde_json::json!({
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [
                            {"id": "same", "type": "function", "function": {"name": "read", "arguments": "{}"}},
                            {"id": "same", "type": "function", "function": {"name": "grep", "arguments": "{}"}}
                        ]
                    },
                    "finish_reason": "tool_calls"
                }]
            }))
            .unwrap();
        assert!(matches!(
            one_openai_message(duplicate_ids),
            Err(ModelError::InvalidResponse { .. })
        ));
    }
}
