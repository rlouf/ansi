//! Pure prompt projection, rendering, and trace construction.

use ansi_substrate::{Derivation, Object, canonical_json, hash_bytes};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::capability::CapabilityId;
use crate::error::AgentError;
use crate::invocation::PromptEnvironment;
use crate::model::ModelInput;
use crate::trace::{AddressedDerivation, AddressedObject, TraceBatch};

mod system;
mod timeline;
mod transform;
mod values;

use system::render_system_prompt;
use timeline::{component_messages, from_message_boundary, project_timeline};
use transform::{apply_transform, transform_producer};
use values::object;

const TOOL_PROTOCOL: &str = "Tool protocol:\n\n- Tools are native Chat Completions function tools exposed by the runtime.\n- You may request multiple read-only tool calls in one turn when useful.\n- Mutating tools apply their effects when you call them.\n- Use a tool only when its schema matches the needed action.\n- Do not mention unavailable tools.\n- If no tool is needed, return a final answer.";
const GREP_POLICY: &str =
    "Use `grep` to locate occurrences before reading files when the target text/symbol is known.";
/// Bounds the historical timeline considered for each model call.
pub const TIMELINE_TAIL_LIMIT: usize = 50;
const DEFAULT_STRUCTURAL_TRIM_CHARS: usize = 120_000;

fn default_tool_choice() -> Value {
    Value::String("auto".to_owned())
}

fn default_max_tokens() -> u64 {
    8_192
}

/// Supplies every pure input to one prompt projection.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PromptInput {
    /// States the current objective.
    pub objective: String,
    /// Carries the prior normalized timeline.
    #[serde(default)]
    pub timeline: Vec<Map<String, Value>>,
    /// Supplies the caller-owned base system prompt.
    #[serde(default)]
    pub system: Option<String>,
    /// Lists canonical capabilities in caller order.
    #[serde(default)]
    pub allowed_capabilities: Vec<CapabilityId>,
    /// Adds explicit project or caller context.
    #[serde(default)]
    pub context: String,
    /// Lists model-facing tool descriptors.
    #[serde(default)]
    pub tools: Vec<Value>,
    /// Selects the model's tool behavior.
    #[serde(default = "default_tool_choice")]
    pub tool_choice: Value,
    /// Bounds completion output tokens.
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u64,
    /// Selects the resolved model.
    #[serde(default)]
    pub selected_model: Option<String>,
    /// Carries the resolved reasoning option.
    #[serde(default)]
    pub thinking: Option<String>,
    /// Carries an optional sampling temperature override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Overrides [`TIMELINE_TAIL_LIMIT`] when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_tail_limit: Option<usize>,
    /// Carries proposals produced earlier in the same invocation.
    #[serde(default)]
    pub current_events: Vec<Map<String, Value>>,
    /// Inserts caller-authorized content before historical messages.
    #[serde(default)]
    pub content_components: Vec<PromptComponent>,
    /// Selects an authored deterministic compaction policy.
    #[serde(default)]
    pub transform: PromptTransform,
}

impl Default for PromptInput {
    fn default() -> Self {
        PromptInput {
            objective: String::new(),
            timeline: Vec::new(),
            system: None,
            allowed_capabilities: Vec::new(),
            context: String::new(),
            tools: Vec::new(),
            tool_choice: default_tool_choice(),
            max_tokens: default_max_tokens(),
            selected_model: None,
            thinking: None,
            temperature: None,
            timeline_tail_limit: None,
            current_events: Vec::new(),
            content_components: Vec::new(),
            transform: PromptTransform::None,
        }
    }
}

/// Selects one deterministic prompt compaction strategy.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptTransform {
    /// Preserves every projected component.
    #[default]
    None,
    /// Replaces large historical read and grep results with trace-linked stubs.
    StructuralTrim {
        /// Trims content whose character count exceeds this boundary.
        #[serde(default = "default_structural_trim_chars")]
        max_content_chars: usize,
    },
    /// Removes the oldest historical exchanges until the estimate fits.
    DropOldest {
        /// Bounds the deterministic approximate input-token count.
        max_tokens: usize,
    },
}

fn default_structural_trim_chars() -> usize {
    DEFAULT_STRUCTURAL_TRIM_CHARS
}

/// Carries one prompt component before or after trace addressing.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PromptComponent {
    /// Names the component's role in prompt construction.
    pub kind: String,
    /// Carries the complete trace payload.
    pub data: Map<String, Value>,
    /// Carries an optional model-facing chat message.
    pub message: Option<Map<String, Value>>,
    /// Names the full, summary, or stub representation.
    pub representation: String,
    /// Identifies the source object when a transform created this component.
    pub source_object_id: Option<String>,
    /// Lists structural source objects.
    pub links: Vec<String>,
    /// Identifies the addressed component after trace construction.
    pub object_id: Option<String>,
}

/// Returns one fully addressed prompt and its exact model request.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PromptBuild {
    /// Preserves component order and assigned object ids.
    pub components: Vec<PromptComponent>,
    /// Carries the provider-neutral model input.
    pub model_input: ModelInput,
    /// Carries the exact OpenAI-compatible request projection.
    pub request_payload: Map<String, Value>,
    /// Identifies the complete prompt object.
    pub prompt_object_id: String,
    /// Preserves component identities in prompt order.
    pub component_object_ids: Vec<String>,
    /// Lists trace objects in address order.
    pub objects: Vec<AddressedObject>,
    /// Lists trace derivations in address order.
    pub derivations: Vec<AddressedDerivation>,
}

/// Builds and addresses one deterministic prompt.
///
/// # Examples
///
/// ```
/// use ansi_agent::{build_prompt, PromptEnvironment, PromptInput};
///
/// let input = PromptInput {
///     objective: "Say hello.".to_owned(),
///     ..PromptInput::default()
/// };
/// let environment = PromptEnvironment {
///     working_directory: "/workspace/ansi".to_owned(),
///     calendar_date: "2026-08-12".to_owned(),
/// };
/// let prompt = build_prompt(&input, &environment).unwrap();
/// assert_eq!(prompt.model_input.messages.len(), 2);
/// ```
///
/// # Errors
///
/// Returns [`AgentError`] when the environment date is invalid or a trace
/// value cannot use the shared canonical encoding.
pub fn build_prompt(
    input: &PromptInput,
    environment: &PromptEnvironment,
) -> Result<PromptBuild, AgentError> {
    let PromptInput {
        objective,
        timeline,
        system,
        allowed_capabilities,
        context,
        tools,
        tool_choice,
        max_tokens,
        selected_model,
        thinking,
        temperature,
        timeline_tail_limit,
        current_events,
        content_components,
        transform,
    } = input;
    let system_content =
        render_system_prompt(system.as_deref(), tools, &environment.calendar_date)?;
    let mut allowed_tools = Vec::new();
    for id in allowed_capabilities {
        allowed_tools.push(Value::String(id.to_string()));
    }
    let mut components = vec![PromptComponent {
        kind: "system_prompt".to_owned(),
        data: object(json!({
            "content": system_content,
            "base_prompt": system,
            "allowed_tools": allowed_tools,
        })),
        message: Some(object(json!({
            "role": "system",
            "content": system_content,
        }))),
        representation: "full".to_owned(),
        source_object_id: None,
        links: Vec::new(),
        object_id: None,
    }];
    components.push(PromptComponent {
        kind: "tool_descriptor_set".to_owned(),
        data: object(json!({
            "allowed_tools": allowed_tools,
            "tools": tools,
        })),
        message: None,
        representation: "full".to_owned(),
        source_object_id: None,
        links: Vec::new(),
        object_id: None,
    });
    let context = context.trim();
    if !context.is_empty() {
        components.push(PromptComponent {
            kind: "project_context".to_owned(),
            data: object(json!({
                "content_address": hash_bytes(context.as_bytes()).to_string(),
                "chars": context.chars().count(),
            })),
            message: None,
            representation: "full".to_owned(),
            source_object_id: None,
            links: Vec::new(),
            object_id: None,
        });
    }
    components.extend(content_components.clone());
    let tail_limit = timeline_tail_limit.unwrap_or(TIMELINE_TAIL_LIMIT);
    let tail_start = timeline.len().saturating_sub(tail_limit);
    let timeline = from_message_boundary(&timeline[tail_start..]);
    components.extend(project_timeline(&timeline, true)?);
    let mut objective_sections = vec![
        objective.clone(),
        format!("cwd:\n{}", environment.working_directory),
    ];
    if !context.is_empty() {
        objective_sections.push(context.to_owned());
    }
    let objective_message = objective_sections.join("\n\n");
    components.push(PromptComponent {
        kind: "user_message".to_owned(),
        data: object(json!({
            "objective": objective,
            "expanded_objective": objective,
            "context": context,
            "message": {
                "role": "user",
                "content": objective_message,
            },
        })),
        message: Some(object(json!({
            "role": "user",
            "content": objective_message,
        }))),
        representation: "full".to_owned(),
        source_object_id: None,
        links: Vec::new(),
        object_id: None,
    });
    components.extend(project_timeline(current_events, false)?);

    let mut trace = TraceBatch::default();
    for component in &mut components {
        let object_id = insert_component(&mut trace, component)?;
        component.object_id = Some(object_id.clone());
    }
    let producer = transform_producer(transform);
    let mut components = apply_transform(components, transform)?;
    for component in &mut components {
        if component.object_id.is_some() {
            continue;
        }
        let object_id = insert_component(&mut trace, component)?;
        component.object_id = Some(object_id.clone());
        if let Some(producer) = producer
            && !component.links.is_empty()
        {
            trace.insert_derivation(Derivation {
                producer: producer.to_owned(),
                output_id: object_id,
                input_ids: component.links.clone(),
                params: Map::new(),
            })?;
        }
    }
    let mut component_object_ids = Vec::new();
    for component in &components {
        if let Some(object_id) = &component.object_id {
            component_object_ids.push(object_id.clone());
        }
    }
    let messages = component_messages(&components);
    let model_input = ModelInput {
        messages: messages.clone(),
        tools: tools.clone(),
        tool_choice: tool_choice.clone(),
        max_tokens: *max_tokens,
        selected_model: selected_model.clone(),
        session_id: None,
        thinking: thinking.clone(),
        temperature: *temperature,
    };
    let request_payload = request_payload(&model_input);
    let payload_bytes = canonical_json(&Value::Object(request_payload.clone()))
        .map_err(|error| AgentError::trace(error.to_string()))?;
    let prompt_object_id = trace.insert_object(Object {
        kind: "prompt".to_owned(),
        schema: "ansi.prompt.v2".to_owned(),
        data: object(json!({
            "payload_address": hash_bytes(&payload_bytes).to_string(),
        })),
        links: component_object_ids.clone(),
    })?;
    let mut derivation_params = object(json!({
        "max_tokens": max_tokens,
        "selected_model": selected_model,
        "thinking": thinking,
    }));
    if let Some(temperature) = temperature {
        derivation_params.insert("temperature".to_owned(), json!(temperature));
    }
    if let Some(tail_limit) = timeline_tail_limit {
        derivation_params.insert("timeline_tail_limit".to_owned(), json!(tail_limit));
    }
    trace.insert_derivation(Derivation {
        producer: "PromptBuilder".to_owned(),
        output_id: prompt_object_id.clone(),
        input_ids: component_object_ids.clone(),
        params: derivation_params,
    })?;
    Ok(PromptBuild {
        components,
        model_input,
        request_payload,
        prompt_object_id,
        component_object_ids,
        objects: trace.objects,
        derivations: trace.derivations,
    })
}

fn insert_component(
    trace: &mut TraceBatch,
    component: &PromptComponent,
) -> Result<String, AgentError> {
    let mut data = component.data.clone();
    if !data.contains_key("message")
        && let Some(message) = &component.message
    {
        data.insert("message".to_owned(), Value::Object(message.clone()));
    }
    data.insert(
        "representation".to_owned(),
        Value::String(component.representation.clone()),
    );
    if let Some(source_object_id) = &component.source_object_id {
        data.insert(
            "source_object_id".to_owned(),
            Value::String(source_object_id.clone()),
        );
    }
    trace.insert_object(Object {
        kind: component.kind.clone(),
        schema: "ansi.prompt_component.v2".to_owned(),
        data,
        links: component.links.clone(),
    })
}

fn request_payload(input: &ModelInput) -> Map<String, Value> {
    let ModelInput {
        messages,
        tools,
        tool_choice,
        max_tokens,
        selected_model,
        session_id: _session_id,
        thinking,
        temperature,
    } = input;
    let mut payload = object(json!({
        "model": selected_model.clone().unwrap_or_default(),
        "messages": messages,
        "temperature": temperature.unwrap_or(0.2),
        "max_tokens": max_tokens,
        "stream_options": {"include_usage": true},
    }));
    match thinking.as_deref() {
        Some("none") => {
            payload.insert(
                "chat_template_kwargs".to_owned(),
                json!({"enable_thinking": false}),
            );
        }
        Some(thinking) => {
            payload.insert(
                "reasoning_effort".to_owned(),
                Value::String(thinking.to_owned()),
            );
        }
        None => {}
    }
    if !tools.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools.clone()));
        payload.insert("tool_choice".to_owned(), tool_choice.clone());
    }
    payload
}
