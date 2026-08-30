//! Builds exact model prompts and records model-visible context replacements.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::error::Error;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::provider::conversation::{Conversation, ConversationMessage, ToolResultMessage};
use crate::provider::model::ModelToolDefinition;
use crate::runtime::trajectory::ActionExecution;
use crate::semantic::action::Action;
use crate::skill::{SkillCatalogSnapshot, SkillManifest, SkillResourceRead};

const CONTEXT_TRANSFORM_ID_DOMAIN: &str = "ansi 2026-08 context transform";

/// Holds one exact provider-neutral model input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    system_prompt: String,
    conversation: Conversation,
    tools: Vec<ModelToolDefinition>,
}

impl Prompt {
    /// Creates a prompt from its exact provider-neutral components.
    #[must_use]
    pub fn new(
        system_prompt: impl Into<String>,
        conversation: Conversation,
        tools: Vec<ModelToolDefinition>,
    ) -> Self {
        Self {
            system_prompt: system_prompt.into(),
            conversation,
            tools,
        }
    }

    /// Returns the complete system instruction.
    #[must_use]
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Returns the exact model-visible conversation.
    #[must_use]
    pub const fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Returns the ordered provider-visible tool definitions.
    #[must_use]
    pub fn tools(&self) -> &[ModelToolDefinition] {
        &self.tools
    }

    /// Estimates serialized input size using four characters per token.
    #[must_use]
    pub fn estimated_tokens(&self) -> usize {
        PromptSizeEstimate::new(self).total_tokens()
    }
}

struct PromptSizeEstimate {
    fixed_chars: usize,
    message_chars: Vec<usize>,
    total_message_chars: usize,
}

impl PromptSizeEstimate {
    fn new(prompt: &Prompt) -> Self {
        let tool_chars =
            serde_json::to_string(&prompt.tools).map_or(0, |serialized| serialized.chars().count());
        let fixed_chars = prompt
            .system_prompt
            .chars()
            .count()
            .saturating_add(tool_chars);
        let mut message_chars = Vec::with_capacity(prompt.conversation.messages().len());
        let mut total_message_chars = 0usize;
        for message in prompt.conversation.messages() {
            let chars =
                serde_json::to_string(message).map_or(0, |serialized| serialized.chars().count());
            total_message_chars = total_message_chars.saturating_add(chars);
            message_chars.push(chars);
        }
        Self {
            fixed_chars,
            message_chars,
            total_message_chars,
        }
    }

    fn total_tokens(&self) -> usize {
        self.tokens_for(self.message_chars.len(), self.total_message_chars)
    }

    fn tokens_for(&self, message_count: usize, message_chars: usize) -> usize {
        let array_chars = message_chars
            .saturating_add(message_count.saturating_sub(1))
            .saturating_add(2);
        self.fixed_chars.saturating_add(array_chars).div_ceil(4)
    }
}

/// Selects the deterministic transformation applied while building a prompt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptTransform {
    /// Preserves the complete model-visible conversation.
    #[default]
    None,
    /// Replaces oversized successful historical read and search results.
    StructuralTrim {
        /// Maximum result size retained verbatim, measured in characters.
        max_content_chars: usize,
    },
    /// Removes complete oldest exchanges until the prompt fits the budget.
    DropOldest {
        /// Maximum prompt size under the deterministic token estimate.
        max_tokens: usize,
    },
}

/// Reports that an exact prompt cannot satisfy its configured policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptError {
    /// Reports that protected prompt content alone exceeds the token budget.
    BudgetTooSmall {
        /// Stores the requested maximum estimated token count.
        max_tokens: usize,
        /// Stores the minimum estimated token count for protected content.
        required_tokens: usize,
    },
}

impl fmt::Display for PromptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BudgetTooSmall {
                max_tokens,
                required_tokens,
            } => write!(
                formatter,
                "prompt requires an estimated {required_tokens} tokens but the configured budget is {max_tokens}"
            ),
        }
    }
}

impl Error for PromptError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptProjection {
    pub(crate) prompt: Arc<Prompt>,
    pub(crate) transform: Option<ContextTransform>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StructuralTrimAction {
    Read,
    Search,
    Other,
}

impl StructuralTrimAction {
    const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Search => "search",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StructuralTrimState {
    actions: BTreeMap<String, StructuralTrimAction>,
}

impl StructuralTrimState {
    pub(crate) fn record(&mut self, execution: &ActionExecution) {
        let action = match &execution.action {
            Action::Read(_read) => StructuralTrimAction::Read,
            Action::Search(_search) => StructuralTrimAction::Search,
            Action::Write(_) | Action::Edit(_) | Action::Glob(_) | Action::Bash(_) => {
                StructuralTrimAction::Other
            }
        };
        self.record_persisted(&execution.tool_call_id, action);
    }

    pub(crate) fn record_persisted(&mut self, tool_call_id: &str, action: StructuralTrimAction) {
        if action == StructuralTrimAction::Other {
            return;
        }
        let Entry::Vacant(entry) = self.actions.entry(tool_call_id.to_owned()) else {
            return;
        };
        entry.insert(action);
    }

    fn action_name(&self, tool_call_id: &str) -> Option<&'static str> {
        match self.actions.get(tool_call_id) {
            Some(action) => Some(action.name()),
            None => None,
        }
    }
}

pub(crate) struct PromptBuilder<'a> {
    system_prompt: &'a str,
    skill_catalog: &'a SkillCatalogSnapshot,
    active_skills: &'a [SkillManifest],
    skill_resource_reads: &'a [SkillResourceRead],
    structural_trim: Option<&'a StructuralTrimState>,
    transform: PromptTransform,
}

impl<'a> PromptBuilder<'a> {
    pub(crate) const fn new(
        system_prompt: &'a str,
        skill_catalog: &'a SkillCatalogSnapshot,
        active_skills: &'a [SkillManifest],
        skill_resource_reads: &'a [SkillResourceRead],
        transform: PromptTransform,
    ) -> Self {
        Self {
            system_prompt,
            skill_catalog,
            active_skills,
            skill_resource_reads,
            structural_trim: None,
            transform,
        }
    }

    pub(crate) const fn with_structural_trim_state(
        mut self,
        structural_trim: &'a StructuralTrimState,
    ) -> Self {
        self.structural_trim = Some(structural_trim);
        self
    }

    pub(crate) fn build(
        &self,
        conversation: &Conversation,
        definitions: &[ModelToolDefinition],
    ) -> Result<PromptProjection, PromptError> {
        let mut tools = definitions.to_vec();
        self.add_skill_tools(&mut tools);
        let system_prompt = self.build_system_prompt();
        let source_prompt = Arc::new(Prompt::new(system_prompt, conversation.clone(), tools));
        match self.transform {
            PromptTransform::None => Ok(PromptProjection {
                prompt: source_prompt,
                transform: None,
            }),
            PromptTransform::StructuralTrim { max_content_chars } => {
                self.structural_trim(source_prompt, max_content_chars)
            }
            PromptTransform::DropOldest { max_tokens } => {
                Self::drop_oldest(source_prompt, max_tokens)
            }
        }
    }

    fn structural_trim(
        &self,
        source_prompt: Arc<Prompt>,
        max_content_chars: usize,
    ) -> Result<PromptProjection, PromptError> {
        let messages = source_prompt.conversation().messages();
        let protected_start = protected_start(messages);
        let mut replacement_messages = messages.to_vec();
        let mut changed = false;
        for (index, message) in replacement_messages.iter_mut().enumerate() {
            if index >= protected_start {
                continue;
            }
            let ConversationMessage::ToolResult(result) = message else {
                continue;
            };
            if result.is_error() || result.content().chars().count() <= max_content_chars {
                continue;
            }
            let Some(action_name) = self.trimmed_action_name(result.tool_call_id()) else {
                continue;
            };
            *result = ToolResultMessage::success(
                result.tool_call_id(),
                result.tool_name(),
                format!(
                    "[trimmed historical {action_name} result; recover by rerunning the {action_name} action]"
                ),
            );
            changed = true;
        }
        if !changed {
            return Ok(PromptProjection {
                prompt: source_prompt,
                transform: None,
            });
        }
        let replacement = Conversation::from_messages(replacement_messages)
            .expect("replacing tool-result content must preserve conversation protocol");
        let transform = ContextTransform::with_parameters(
            "PromptStructuralTrim",
            "v1",
            serde_json::json!({"max_content_chars": max_content_chars}),
            source_prompt.conversation().clone(),
            replacement.clone(),
        );
        Ok(PromptProjection {
            prompt: Arc::new(Prompt::new(
                source_prompt.system_prompt().to_owned(),
                replacement,
                source_prompt.tools().to_vec(),
            )),
            transform: Some(transform),
        })
    }

    fn drop_oldest(
        source_prompt: Arc<Prompt>,
        max_tokens: usize,
    ) -> Result<PromptProjection, PromptError> {
        let estimate = PromptSizeEstimate::new(&source_prompt);
        let source_estimated_tokens = estimate.total_tokens();
        if source_estimated_tokens <= max_tokens {
            return Ok(PromptProjection {
                prompt: source_prompt,
                transform: None,
            });
        }

        let messages = source_prompt.conversation().messages();
        let removable_units = removable_units(messages);
        let mut retained_count = messages.len();
        let mut retained_message_chars = estimate.total_message_chars;
        let mut replacement_estimated_tokens = source_estimated_tokens;
        let mut cut = None;
        for (unit_index, unit) in removable_units.iter().enumerate() {
            for message_index in unit.clone() {
                retained_count = retained_count.saturating_sub(1);
                retained_message_chars =
                    retained_message_chars.saturating_sub(estimate.message_chars[message_index]);
            }
            replacement_estimated_tokens =
                estimate.tokens_for(retained_count, retained_message_chars);
            if replacement_estimated_tokens <= max_tokens {
                cut = Some(unit_index.saturating_add(1));
                break;
            }
        }

        let Some(cut) = cut else {
            return Err(PromptError::BudgetTooSmall {
                max_tokens,
                required_tokens: replacement_estimated_tokens,
            });
        };
        let retained = retained_messages(messages, &removable_units[..cut]);
        let replacement = Conversation::from_messages(retained)
            .expect("dropping complete exchanges or rounds must preserve conversation protocol");
        let system_prompt = source_prompt.system_prompt().to_owned();
        let source = source_prompt.conversation().clone();
        let tools = source_prompt.tools().to_vec();
        let transform = ContextTransform::with_parameters(
            "PromptDropOldest",
            "v1",
            serde_json::json!({
                "max_tokens": max_tokens,
                "estimated_tokens_before": source_estimated_tokens,
                "estimated_tokens_after": replacement_estimated_tokens,
            }),
            source,
            replacement.clone(),
        );
        Ok(PromptProjection {
            prompt: Arc::new(Prompt::new(system_prompt, replacement, tools)),
            transform: Some(transform),
        })
    }

    fn trimmed_action_name(&self, tool_call_id: &str) -> Option<&'static str> {
        self.structural_trim?.action_name(tool_call_id)
    }

    fn selected_active_skills(&self) -> Vec<&SkillManifest> {
        let mut active = Vec::new();
        for manifest in self.active_skills {
            if self.skill_catalog.get(&manifest.name).is_some() {
                active.push(manifest);
            }
        }
        active
    }

    fn add_skill_tools(&self, definitions: &mut Vec<ModelToolDefinition>) {
        if self.skill_catalog.effective.is_empty() {
            return;
        }
        let mut names = Vec::new();
        let mut description =
            String::from("Activate a relevant skill before following it. Available skills:\n");
        for manifest in &self.skill_catalog.effective {
            names.push(manifest.name.clone());
            description.push_str("- ");
            description.push_str(&manifest.name);
            description.push_str(": ");
            description.push_str(&manifest.description);
            description.push('\n');
        }
        definitions.push(ModelToolDefinition::new(
            "activate_skill",
            description,
            serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "enum": names}
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        ));
        let active = self.selected_active_skills();
        if active.is_empty() {
            return;
        }
        let mut names = Vec::new();
        for manifest in &active {
            names.push(manifest.name.clone());
        }
        definitions.push(ModelToolDefinition::new(
            "read_skill_resource",
            "Read one UTF-8 resource from an active skill package.",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "skill": {"type": "string", "enum": names},
                    "path": {"type": "string", "minLength": 1}
                },
                "required": ["skill", "path"],
                "additionalProperties": false
            }),
        ));
    }

    fn build_system_prompt(&self) -> String {
        let active = self.selected_active_skills();
        if active.is_empty() {
            return self.system_prompt.to_owned();
        }
        let mut prompt = self.system_prompt.to_owned();
        prompt.push_str("\n\n<activated_skills>\n");
        for manifest in &active {
            prompt.push_str("  <skill_content name=\"");
            prompt.push_str(&escape_xml(&manifest.name));
            prompt.push_str("\" location=\"");
            prompt.push_str(&escape_xml(&manifest.discovered_path.display().to_string()));
            prompt.push_str("\">\n");
            prompt.push_str(&manifest.body);
            if !manifest.body.ends_with('\n') {
                prompt.push('\n');
            }
            prompt.push_str("    <skill_resources>\n");
            for resource in &manifest.resources {
                prompt.push_str("      <file>");
                prompt.push_str(&escape_xml(&resource.display().to_string()));
                prompt.push_str("</file>\n");
            }
            prompt.push_str("    </skill_resources>\n");
            prompt.push_str(
                "    Relative paths are resolved from the skill directory.\n  </skill_content>\n",
            );
        }
        for resource in self.skill_resource_reads {
            if !active.iter().any(|manifest| {
                manifest.name == resource.skill && manifest.digest == resource.manifest_digest
            }) {
                continue;
            }
            prompt.push_str("  <skill_resource_content skill=\"");
            prompt.push_str(&escape_xml(&resource.skill));
            prompt.push_str("\" path=\"");
            prompt.push_str(&escape_xml(&resource.path.display().to_string()));
            prompt.push_str("\">\n");
            prompt.push_str(&resource.contents);
            if !resource.contents.ends_with('\n') {
                prompt.push('\n');
            }
            prompt.push_str("  </skill_resource_content>\n");
        }
        prompt.push_str("</activated_skills>");
        prompt
    }
}

/// Returns the index where the protected tail of a conversation begins.
///
/// The latest user message anchors the current task, and the in-flight round
/// (the last assistant message with its tool results) carries the evidence the
/// model is acting on right now. Everything before that round is history the
/// model has already consumed, including earlier rounds of the same exchange,
/// which is what lets a single long task be compacted at all.
fn protected_start(messages: &[ConversationMessage]) -> usize {
    let latest_user = messages
        .iter()
        .rposition(|message| matches!(message, ConversationMessage::User(_)))
        .unwrap_or(0);
    messages
        .iter()
        .rposition(|message| matches!(message, ConversationMessage::Assistant(_)))
        .filter(|round| *round > latest_user)
        .unwrap_or(latest_user)
}

fn removable_units(messages: &[ConversationMessage]) -> Vec<Range<usize>> {
    let mut units = Vec::new();
    let mut exchange_start = 0;
    for (index, message) in messages.iter().enumerate().skip(1) {
        match message {
            ConversationMessage::User(_) => {
                units.push(exchange_start..index);
                exchange_start = index;
            }
            ConversationMessage::Assistant(_) | ConversationMessage::ToolResult(_) => {}
        }
    }

    let mut round_start = None;
    for (index, message) in messages.iter().enumerate().skip(exchange_start) {
        match message {
            ConversationMessage::Assistant(_) => {
                if let Some(start) = round_start {
                    units.push(start..index);
                }
                round_start = Some(index);
            }
            ConversationMessage::User(_) | ConversationMessage::ToolResult(_) => {}
        }
    }
    units
}

fn retained_messages(
    messages: &[ConversationMessage],
    removed_units: &[Range<usize>],
) -> Vec<ConversationMessage> {
    let mut removed = vec![false; messages.len()];
    let mut removed_count = 0;
    for unit in removed_units {
        for index in unit.clone() {
            removed[index] = true;
            removed_count += 1;
        }
    }
    let mut retained = Vec::with_capacity(messages.len().saturating_sub(removed_count));
    for (index, message) in messages.iter().enumerate() {
        if removed[index] {
            continue;
        }
        retained.push(message.clone());
    }
    retained
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Identifies one deterministic model-context replacement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContextTransformId(String);

impl ContextTransformId {
    /// Returns the domain-separated transform identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Replaces a model-visible conversation while retaining its exact source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextTransform {
    id: ContextTransformId,
    producer: String,
    version: String,
    parameters: serde_json::Value,
    source: Conversation,
    replacement: Conversation,
}

impl ContextTransform {
    /// Creates a deterministic context replacement record.
    #[must_use]
    pub fn new(
        producer: impl Into<String>,
        version: impl Into<String>,
        source: Conversation,
        replacement: Conversation,
    ) -> Self {
        Self::with_parameters(
            producer,
            version,
            serde_json::json!({}),
            source,
            replacement,
        )
    }

    pub(crate) fn with_parameters(
        producer: impl Into<String>,
        version: impl Into<String>,
        parameters: serde_json::Value,
        source: Conversation,
        replacement: Conversation,
    ) -> Self {
        let producer = producer.into();
        let version = version.into();
        let mut hasher = blake3::Hasher::new_derive_key(CONTEXT_TRANSFORM_ID_DOMAIN);
        hasher.update(producer.as_bytes());
        hasher.update(&[0]);
        hasher.update(version.as_bytes());
        hasher.update(&[0]);
        let encoded_parameters = serde_json::to_vec(&parameters)
            .expect("context transform parameters must remain JSON-serializable");
        hasher.update(&encoded_parameters);
        hasher.update(&[0]);
        hasher.update(source.cursor().chain_digest().as_bytes());
        hasher.update(&[0]);
        hasher.update(replacement.cursor().chain_digest().as_bytes());
        let id = ContextTransformId(format!("ctx:{}", hasher.finalize().to_hex()));
        Self {
            id,
            producer,
            version,
            parameters,
            source,
            replacement,
        }
    }

    /// Returns the stable identity of this transform.
    #[must_use]
    pub const fn id(&self) -> &ContextTransformId {
        &self.id
    }

    /// Returns the component that produced the replacement.
    #[must_use]
    pub fn producer(&self) -> &str {
        &self.producer
    }

    /// Returns the producer-owned transformation version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Returns the exact producer-owned transformation parameters.
    #[must_use]
    pub const fn parameters(&self) -> &serde_json::Value {
        &self.parameters
    }

    /// Returns the exact model context replaced by this transform.
    #[must_use]
    pub const fn source(&self) -> &Conversation {
        &self.source
    }

    /// Returns the exact model context emitted by this transform.
    #[must_use]
    pub const fn replacement(&self) -> &Conversation {
        &self.replacement
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::model::ModelToolDefinition;
    use crate::skill::SkillCatalogSnapshot;

    #[test]
    fn prompt_preserves_exact_provider_neutral_inputs() {
        let conversation = Conversation::new("inspect the workspace").expect("conversation");
        let tools = vec![
            ModelToolDefinition::new("read", "read a file", serde_json::json!({"type": "object"})),
            ModelToolDefinition::new(
                "search",
                "search files",
                serde_json::json!({"type": "object"}),
            ),
        ];

        let prompt = Prompt::new("system", conversation.clone(), tools.clone());

        assert_eq!(prompt.system_prompt(), "system");
        assert_eq!(prompt.conversation(), &conversation);
        assert_eq!(prompt.tools(), tools);
    }

    #[test]
    fn prompt_builder_is_deterministic_without_context_transformation() {
        let catalog = SkillCatalogSnapshot::empty();
        let conversation = Conversation::new("inspect the workspace").expect("conversation");
        let tools = vec![ModelToolDefinition::new(
            "read",
            "read a file",
            serde_json::json!({"type": "object"}),
        )];
        let builder = PromptBuilder::new("system", &catalog, &[], &[], PromptTransform::None);

        let first = builder.build(&conversation, &tools).expect("first prompt");
        let second = builder.build(&conversation, &tools).expect("second prompt");

        assert_eq!(first, second);
        assert_eq!(first.prompt.system_prompt(), "system");
        assert_eq!(first.prompt.conversation(), &conversation);
        assert_eq!(first.prompt.tools(), tools);
        assert_eq!(first.transform, None);
    }

    #[test]
    fn identity_commits_to_both_contexts_and_the_transformer() {
        let source = Conversation::new("original").expect("source");
        let replacement = Conversation::new("summary").expect("replacement");
        let first = ContextTransform::new("summarizer", "v1", source.clone(), replacement.clone());
        let same = ContextTransform::new("summarizer", "v1", source, replacement.clone());
        let changed = ContextTransform::new(
            "summarizer",
            "v2",
            Conversation::new("original").expect("source"),
            replacement,
        );

        assert_eq!(first.id(), same.id());
        assert_ne!(first.id(), changed.id());
    }
}
