//! Maps model-facing calls or constrained text to canonical internal invocations.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::conversation::ToolCall;
use crate::model::ModelToolDefinition;
use crate::tool::{ToolErrorCode, ToolId, ToolInvocation, ToolOutcome};

/// One bounded model-visible result emitted by a presentation binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecution {
    content: String,
    is_error: bool,
    error_code: Option<ToolErrorCode>,
}

impl ToolExecution {
    /// Creates a successful model-visible result.
    #[must_use]
    pub fn success(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            error_code: None,
        }
    }

    /// Creates a recoverable result with a stable error code.
    #[must_use]
    pub fn error(code: ToolErrorCode, message: impl AsRef<str>) -> Self {
        Self {
            content: format!("Error [{}]: {}", code.as_str(), message.as_ref()),
            is_error: true,
            error_code: Some(code),
        }
    }

    /// Returns the exact text appended to the conversation.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Returns whether the model should treat this observation as an error.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        self.is_error
    }

    /// Returns the stable failure category when one exists.
    #[must_use]
    pub const fn error_code(&self) -> Option<ToolErrorCode> {
        self.error_code
    }

    /// Consumes the result and returns its content without cloning it.
    #[must_use]
    pub fn into_content(self) -> String {
        self.content
    }

    pub(crate) fn from_outcome(outcome: ToolOutcome) -> Self {
        let (content, is_error, error_code) = outcome.into_parts();
        if let Some(code) = error_code.filter(|_code| is_error) {
            return Self::error(code, content);
        }
        Self {
            content,
            is_error,
            error_code,
        }
    }
}

/// Reports an invalid profile-owned model surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceError {
    /// A binding targets no registered internal capability.
    UnknownTarget {
        /// Stores the unresolved internal identity.
        tool: ToolId,
    },
    /// Two structured bindings expose the same model-visible name.
    DuplicateStructuredName {
        /// Stores the duplicated model-visible name.
        name: String,
    },
    /// Two text bindings declare the same complete command trigger.
    DuplicateTextTrigger {
        /// Stores the duplicated trigger.
        trigger: String,
    },
    /// A structured definition or text binding contains an empty identity.
    EmptyPresentationIdentity,
    /// A structured definition has an empty description or non-object schema.
    InvalidStructuredDefinition {
        /// Stores the invalid model-visible name.
        name: String,
    },
}

impl fmt::Display for SurfaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTarget { tool } => {
                write!(
                    formatter,
                    "presentation targets unknown tool {}",
                    tool.as_str()
                )
            }
            Self::DuplicateStructuredName { name } => {
                write!(formatter, "duplicate model-visible tool name {name}")
            }
            Self::DuplicateTextTrigger { trigger } => {
                write!(formatter, "duplicate text presentation trigger {trigger}")
            }
            Self::EmptyPresentationIdentity => {
                formatter.write_str("presentation names and triggers cannot be empty")
            }
            Self::InvalidStructuredDefinition { name } => {
                write!(
                    formatter,
                    "model-visible tool {name} has an invalid definition"
                )
            }
        }
    }
}

impl Error for SurfaceError {}

/// Reports why model-authored syntax could not become a canonical invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationError {
    message: String,
}

impl PresentationError {
    /// Creates one model-visible presentation error.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for PresentationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for PresentationError {}

/// Declares the command word used to select one constrained text binding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommandTrigger(String);

impl CommandTrigger {
    /// Creates a command trigger. Empty triggers are rejected during surface compilation.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the declared command word.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns whether text begins with this complete command word.
    #[must_use]
    pub fn matches(&self, text: &str) -> bool {
        text == self.0
            || text
                .strip_prefix(&self.0)
                .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
    }
}

/// One profile-owned mapping from model representation to internal capability.
pub trait ToolPresentation: Send + Sync {
    /// Returns the canonical capability targeted by this binding.
    fn target(&self) -> &ToolId;

    /// Returns a provider-visible structured definition, when applicable.
    fn model_definition(&self) -> Option<ModelToolDefinition>;

    /// Returns a declared constrained-text trigger, when applicable.
    fn text_trigger(&self) -> Option<&CommandTrigger>;

    /// Returns the synthetic correlation name for constrained text.
    fn synthetic_name(&self) -> Option<&str>;

    /// Attempts to decode one provider-visible structured call.
    ///
    /// # Errors
    ///
    /// Returns an error when this binding owns the call name but its arguments
    /// are malformed.
    fn decode_call(&self, call: &ToolCall) -> Result<Option<ToolInvocation>, PresentationError>;

    /// Attempts to decode constrained assistant text.
    ///
    /// # Errors
    ///
    /// Returns an error when this binding owns the text trigger but its syntax
    /// is malformed.
    fn decode_text(&self, text: &str) -> Result<Option<ToolInvocation>, PresentationError>;

    /// Converts an internal outcome into model-visible result content.
    fn encode_result(&self, outcome: ToolOutcome) -> ToolExecution {
        ToolExecution::from_outcome(outcome)
    }
}

/// Cloneable type-erased presentation binding stored by profiles.
#[derive(Clone)]
pub struct ToolBinding(Arc<dyn ToolPresentation>);

impl ToolBinding {
    /// Erases one concrete presentation for profile storage.
    #[must_use]
    pub fn new(presentation: impl ToolPresentation + 'static) -> Self {
        Self(Arc::new(presentation))
    }

    pub(crate) fn presentation(&self) -> &dyn ToolPresentation {
        self.0.as_ref()
    }
}

impl fmt::Debug for ToolBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolBinding")
            .field("target", self.presentation().target())
            .field(
                "model_name",
                &self
                    .presentation()
                    .model_definition()
                    .map(|definition| definition.name().to_owned()),
            )
            .field("text_trigger", &self.presentation().text_trigger())
            .finish()
    }
}

type ArgumentDecoder =
    dyn Fn(serde_json::Value) -> Result<serde_json::Value, PresentationError> + Send + Sync;

/// Presents one internal capability as a provider-native structured function.
pub struct StructuredTool {
    target: ToolId,
    definition: ModelToolDefinition,
    decoder: Arc<ArgumentDecoder>,
}

impl StructuredTool {
    /// Creates an identity-argument structured presentation.
    #[must_use]
    pub fn new(target: ToolId, definition: ModelToolDefinition) -> Self {
        Self {
            target,
            definition,
            decoder: Arc::new(Ok),
        }
    }

    /// Replaces the model-to-canonical argument decoder.
    #[must_use]
    pub fn decode_with(
        mut self,
        decoder: impl Fn(serde_json::Value) -> Result<serde_json::Value, PresentationError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.decoder = Arc::new(decoder);
        self
    }
}

impl ToolPresentation for StructuredTool {
    fn target(&self) -> &ToolId {
        &self.target
    }

    fn model_definition(&self) -> Option<ModelToolDefinition> {
        Some(self.definition.clone())
    }

    fn text_trigger(&self) -> Option<&CommandTrigger> {
        None
    }

    fn synthetic_name(&self) -> Option<&str> {
        None
    }

    fn decode_call(&self, call: &ToolCall) -> Result<Option<ToolInvocation>, PresentationError> {
        if call.name() != self.definition.name() {
            return Ok(None);
        }
        let arguments = serde_json::from_str(call.arguments_json()).map_err(|error| {
            PresentationError::new(format!("{} arguments are invalid: {error}", call.name()))
        })?;
        let arguments = (self.decoder)(arguments)?;
        Ok(Some(ToolInvocation::new(self.target.clone(), arguments)))
    }

    fn decode_text(&self, _text: &str) -> Result<Option<ToolInvocation>, PresentationError> {
        Ok(None)
    }
}

/// Strict codec for one constrained text presentation.
pub trait CommandCodec: Send + Sync {
    /// Converts complete command text into canonical arguments.
    ///
    /// # Errors
    ///
    /// Returns a typed presentation error for malformed syntax.
    fn decode(&self, text: &str) -> Result<serde_json::Value, PresentationError>;
}

/// Presents one internal capability as constrained assistant command text.
pub struct CommandTool<C> {
    target: ToolId,
    trigger: CommandTrigger,
    synthetic_name: String,
    codec: C,
}

impl<C> CommandTool<C> {
    /// Creates one constrained text binding.
    #[must_use]
    pub fn new(
        target: ToolId,
        trigger: CommandTrigger,
        synthetic_name: impl Into<String>,
        codec: C,
    ) -> Self {
        Self {
            target,
            trigger,
            synthetic_name: synthetic_name.into(),
            codec,
        }
    }
}

impl<C> ToolPresentation for CommandTool<C>
where
    C: CommandCodec,
{
    fn target(&self) -> &ToolId {
        &self.target
    }

    fn model_definition(&self) -> Option<ModelToolDefinition> {
        None
    }

    fn text_trigger(&self) -> Option<&CommandTrigger> {
        Some(&self.trigger)
    }

    fn synthetic_name(&self) -> Option<&str> {
        Some(&self.synthetic_name)
    }

    fn decode_call(&self, _call: &ToolCall) -> Result<Option<ToolInvocation>, PresentationError> {
        Ok(None)
    }

    fn decode_text(&self, text: &str) -> Result<Option<ToolInvocation>, PresentationError> {
        if !self.trigger.matches(text) {
            return Ok(None);
        }
        Ok(Some(ToolInvocation::new(
            self.target.clone(),
            self.codec.decode(text)?,
        )))
    }
}

/// One invocation decoded through a specific profile binding.
#[derive(Debug)]
pub(crate) struct DecodedInvocation {
    binding_index: usize,
    invocation: ToolInvocation,
}

impl DecodedInvocation {
    pub(crate) const fn binding_index(&self) -> usize {
        self.binding_index
    }

    pub(crate) fn into_invocation(self) -> ToolInvocation {
        self.invocation
    }
}

/// Validated bidirectional model surface compiled from one profile.
///
/// Compilers may inspect this value to produce a provider-specific generation
/// artifact. Decoding remains owned by the runtime so model output is always
/// lowered against the same profile that was compiled.
#[derive(Clone, Debug)]
pub struct ModelSurface {
    bindings: Vec<ToolBinding>,
    structured_definitions: Vec<ModelToolDefinition>,
    structured_bindings: BTreeMap<String, usize>,
    text_bindings: BTreeMap<String, usize>,
}

impl ModelSurface {
    pub(crate) fn compile(
        bindings: &[ToolBinding],
        registered_tools: &BTreeSet<ToolId>,
    ) -> Result<Self, SurfaceError> {
        let mut structured_definitions = Vec::new();
        let mut structured_bindings = BTreeMap::new();
        let mut text_bindings: BTreeMap<String, usize> = BTreeMap::new();
        for (binding_index, binding) in bindings.iter().enumerate() {
            let presentation = binding.presentation();
            if !registered_tools.contains(presentation.target()) {
                return Err(SurfaceError::UnknownTarget {
                    tool: presentation.target().clone(),
                });
            }
            if let Some(definition) = presentation.model_definition() {
                let name = definition.name().to_owned();
                if name.trim().is_empty() {
                    return Err(SurfaceError::EmptyPresentationIdentity);
                }
                if definition.description().trim().is_empty()
                    || !definition.parameters().is_object()
                {
                    return Err(SurfaceError::InvalidStructuredDefinition { name });
                }
                if structured_bindings
                    .insert(name.clone(), binding_index)
                    .is_some()
                {
                    return Err(SurfaceError::DuplicateStructuredName { name });
                }
                structured_definitions.push(definition);
            }
            if let Some(trigger) = presentation.text_trigger() {
                let trigger = trigger.as_str().to_owned();
                if trigger.trim().is_empty()
                    || presentation
                        .synthetic_name()
                        .is_none_or(|name| name.trim().is_empty())
                {
                    return Err(SurfaceError::EmptyPresentationIdentity);
                }
                let ambiguous = text_bindings.keys().any(|existing| {
                    CommandTrigger::new(existing.clone()).matches(&trigger)
                        || CommandTrigger::new(trigger.clone()).matches(existing)
                });
                if ambiguous
                    || text_bindings
                        .insert(trigger.clone(), binding_index)
                        .is_some()
                {
                    return Err(SurfaceError::DuplicateTextTrigger { trigger });
                }
            }
        }
        Ok(Self {
            bindings: bindings.to_vec(),
            structured_definitions,
            structured_bindings,
            text_bindings,
        })
    }

    /// Returns the profile-authored structured definitions before constraint
    /// compilation.
    #[must_use]
    pub fn definitions(&self) -> &[ModelToolDefinition] {
        &self.structured_definitions
    }

    /// Returns the canonical capability targeted by one model-visible tool.
    #[must_use]
    pub fn target_for(&self, model_name: &str) -> Option<&ToolId> {
        let binding = *self.structured_bindings.get(model_name)?;
        Some(self.bindings[binding].presentation().target())
    }

    pub(crate) fn text_binding(&self, text: &str) -> Result<Option<usize>, PresentationError> {
        let matches = self
            .text_bindings
            .iter()
            .filter(|(trigger, _)| CommandTrigger((*trigger).clone()).matches(text))
            .map(|(_, binding_index)| *binding_index)
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [] => Ok(None),
            [binding_index] => Ok(Some(*binding_index)),
            _ => Err(PresentationError::new(
                "assistant text matched multiple presentation bindings",
            )),
        }
    }

    pub(crate) fn decode_call(
        &self,
        call: &ToolCall,
    ) -> Result<Option<DecodedInvocation>, PresentationError> {
        let Some(binding_index) = self.structured_bindings.get(call.name()).copied() else {
            return Ok(None);
        };
        let invocation = self.bindings[binding_index]
            .presentation()
            .decode_call(call)?
            .ok_or_else(|| {
                PresentationError::new(format!(
                    "presentation for {} declined its registered call name",
                    call.name()
                ))
            })?;
        Ok(Some(DecodedInvocation {
            binding_index,
            invocation,
        }))
    }

    pub(crate) fn decode_text(
        &self,
        text: &str,
    ) -> Result<Option<DecodedInvocation>, PresentationError> {
        let Some(binding_index) = self.text_binding(text)? else {
            return Ok(None);
        };
        let invocation = self.bindings[binding_index]
            .presentation()
            .decode_text(text)?
            .ok_or_else(|| {
                PresentationError::new("text presentation declined its declared trigger")
            })?;
        Ok(Some(DecodedInvocation {
            binding_index,
            invocation,
        }))
    }

    pub(crate) fn synthetic_name(&self, binding_index: usize) -> Option<&str> {
        self.bindings
            .get(binding_index)?
            .presentation()
            .synthetic_name()
    }

    pub(crate) fn encode_result(
        &self,
        binding_index: usize,
        outcome: ToolOutcome,
    ) -> ToolExecution {
        self.bindings[binding_index]
            .presentation()
            .encode_result(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoCodec;

    impl CommandCodec for EchoCodec {
        fn decode(&self, text: &str) -> Result<serde_json::Value, PresentationError> {
            let value = text
                .strip_prefix("echo ")
                .ok_or_else(|| PresentationError::new("echo requires one value"))?;
            Ok(serde_json::json!({"value": value}))
        }
    }

    fn definition(name: &str) -> ModelToolDefinition {
        ModelToolDefinition::new(name, "Test tool.", serde_json::json!({"type": "object"}))
    }

    #[test]
    fn surface_decodes_structured_and_text_presentations() {
        let tool = ToolId::new("test.echo");
        let registered = BTreeSet::from([tool.clone()]);
        let bindings = vec![
            ToolBinding::new(
                StructuredTool::new(tool.clone(), definition("say"))
                    .decode_with(|arguments| Ok(serde_json::json!({"value": arguments["text"]}))),
            ),
            ToolBinding::new(CommandTool::new(
                tool.clone(),
                CommandTrigger::new("echo"),
                "shell_command",
                EchoCodec,
            )),
        ];
        let surface = ModelSurface::compile(&bindings, &registered).unwrap();

        assert_eq!(surface.definitions()[0].name(), "say");
        let structured = surface
            .decode_call(&ToolCall::new("a", "say", r#"{"text":"hello"}"#))
            .unwrap()
            .unwrap()
            .into_invocation();
        assert_eq!(structured.tool(), &tool);
        assert_eq!(
            structured.arguments(),
            &serde_json::json!({"value": "hello"})
        );
        let text = surface
            .decode_text("echo hello")
            .unwrap()
            .unwrap()
            .into_invocation();
        assert_eq!(text.arguments(), &serde_json::json!({"value": "hello"}));
    }

    #[test]
    fn surface_rejects_missing_targets_and_conflicting_names() {
        let missing = ToolBinding::new(StructuredTool::new(
            ToolId::new("missing"),
            definition("echo"),
        ));
        assert!(matches!(
            ModelSurface::compile(&[missing], &BTreeSet::new()),
            Err(SurfaceError::UnknownTarget { .. })
        ));

        let tool = ToolId::new("test.echo");
        let registered = BTreeSet::from([tool.clone()]);
        let duplicate = vec![
            ToolBinding::new(StructuredTool::new(tool.clone(), definition("echo"))),
            ToolBinding::new(StructuredTool::new(tool, definition("echo"))),
        ];
        assert!(matches!(
            ModelSurface::compile(&duplicate, &registered),
            Err(SurfaceError::DuplicateStructuredName { .. })
        ));
    }
}
