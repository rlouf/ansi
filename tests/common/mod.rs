//! Test doubles shared by the integration suites.
//!
//! One scripted model replaces the per-file copies so every suite records
//! requests the same way, and every harness built here is isolated from the
//! developer's `$HOME` skills and API keys.

#![allow(dead_code)]

use std::cell::Cell;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ansi::capability::CancellationToken;
use ansi::provider::conversation::{
    AssistantMessage, ConversationCursor, ConversationMessage, ToolCall,
};
use ansi::provider::model::{
    ConversationModel, ModelError, ModelEvent, ModelEventSink, ModelOutput, ModelRequest,
    ModelRequestMetadata, ModelRequestMode, Prompt, ProviderResponseArtifact,
};
use ansi::runtime::agent::CodingAgent;
use ansi::skill::SkillDiscoveryPolicy;
use ansi::surface::profile::ModelProfile;
use ansi::world::filesystem::FilesystemProvider;
use ansi::{Harness, HarnessBuilder, SessionOptions};
use serde_json::json;

/// Everything a test may want to assert about one dispatched request.
#[derive(Debug, Clone)]
pub struct RequestRecord {
    pub request: ModelRequest,
    pub prompt: Prompt,
    pub cursor: ConversationCursor,
    pub tool_names: Vec<String>,
    pub system_prompt: String,
    pub last_result_is_error: Option<bool>,
}

impl RequestRecord {
    pub fn prompt(&self) -> &Prompt {
        &self.prompt
    }
}

/// A deterministic model that replays scripted outputs and records requests.
#[derive(Debug)]
pub struct ScriptedModel {
    outputs: VecDeque<Result<ModelOutput, ModelError>>,
    repeated: Option<AssistantMessage>,
    pub requests: Vec<RequestRecord>,
    pub preparation_count: Cell<usize>,
    streamed_delta: Option<String>,
    delay: Duration,
    captured: Option<Arc<Mutex<Vec<ModelRequest>>>>,
}

impl ScriptedModel {
    pub fn new(outputs: Vec<Result<ModelOutput, ModelError>>) -> Self {
        Self {
            outputs: outputs.into(),
            repeated: None,
            requests: Vec::new(),
            preparation_count: Cell::new(0),
            streamed_delta: None,
            delay: Duration::ZERO,
            captured: None,
        }
    }

    pub fn from_messages(messages: Vec<AssistantMessage>) -> Self {
        let mut outputs = Vec::with_capacity(messages.len());
        for message in messages {
            outputs.push(output(message));
        }
        Self::new(outputs)
    }

    /// Returns the same message for every generation, forever.
    pub fn repeating(message: AssistantMessage) -> Self {
        let mut model = Self::new(Vec::new());
        model.repeated = Some(message);
        model
    }

    /// Shares the dispatched requests with the test through a lock, for
    /// models owned by an interpreter running on another thread.
    pub fn capturing(messages: Vec<AssistantMessage>) -> (Self, Arc<Mutex<Vec<ModelRequest>>>) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut model = Self::from_messages(messages);
        model.captured = Some(Arc::clone(&captured));
        (model, captured)
    }

    pub fn streaming(message: AssistantMessage) -> Self {
        let delta = message.content().to_owned();
        Self::streaming_prefix(message, &delta)
    }

    pub fn streaming_prefix(message: AssistantMessage, prefix: &str) -> Self {
        let mut model = Self::from_messages(vec![message]);
        model.streamed_delta = Some(prefix.to_owned());
        model
    }

    pub fn with_provider_response(
        message: AssistantMessage,
        provider_response: ProviderResponseArtifact,
    ) -> Self {
        let mut generated = ModelOutput {
            message,
            usage: None,
            timing: None,
            provider_response: None,
        };
        generated.provider_response = Some(provider_response);
        Self::new(vec![Ok(generated)])
    }

    pub fn delayed(message: AssistantMessage, delay: Duration) -> Self {
        let mut model = Self::from_messages(vec![message]);
        model.delay = delay;
        model
    }

    fn next(&mut self) -> Result<ModelOutput, ModelError> {
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        if let Some(message) = &self.repeated {
            return output(message.clone());
        }
        let Some(generated) = self.outputs.pop_front() else {
            return Err(ModelError::InvalidResponse {
                message: "script exhausted".to_owned(),
            });
        };
        generated
    }
}

impl ConversationModel for ScriptedModel {
    fn prepare_request(
        &self,
        prompt: Arc<Prompt>,
        mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        self.preparation_count
            .set(self.preparation_count.get().saturating_add(1));
        let metadata = ModelRequestMetadata::new("scripted", "test", json!({"mode": mode}));
        let payload = json!({
            "system_prompt": prompt.system_prompt(),
            "conversation": prompt.conversation(),
            "tools": prompt.tools(),
            "mode": mode,
        });
        Ok(ModelRequest::new(metadata, mode, prompt, payload))
    }

    fn generate(
        &mut self,
        request: &ModelRequest,
        events: &mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
        if cancellation.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        if let Some(captured) = &self.captured {
            captured
                .lock()
                .expect("captured request lock")
                .push(request.clone());
        }
        let prompt = request.prompt();
        let mut tool_names = Vec::new();
        for definition in prompt.tools() {
            tool_names.push(definition.name().to_owned());
        }
        let last_result_is_error = match prompt.conversation().messages().last() {
            Some(ConversationMessage::ToolResult(result)) => Some(result.is_error()),
            Some(ConversationMessage::User(_) | ConversationMessage::Assistant(_)) | None => None,
        };
        self.requests.push(RequestRecord {
            request: request.clone(),
            prompt: prompt.clone(),
            cursor: prompt.conversation().cursor(),
            tool_names,
            system_prompt: prompt.system_prompt().to_owned(),
            last_result_is_error,
        });
        let generated = self.next()?;
        if let Some(delta) = &self.streamed_delta {
            events.emit(ModelEvent::AssistantTextDelta(delta.clone()));
        }
        Ok(generated)
    }
}

pub fn output(message: AssistantMessage) -> Result<ModelOutput, ModelError> {
    Ok(ModelOutput {
        message,
        usage: None,
        timing: None,
        provider_response: None,
    })
}

pub fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall::new(id, name, serde_json::to_string(&arguments).unwrap())
}

/// The packaged harness with skill discovery cut off from `$HOME`.
pub fn builtin_harness() -> Harness {
    HarnessBuilder::builtin()
        .skill_discovery(SkillDiscoveryPolicy::explicit(Vec::new()))
        .build()
        .unwrap()
}

/// A filesystem-backed agent for one profile, without environment discovery
/// so tool descriptions stay stable across machines.
pub fn harness_agent<M: ConversationModel>(
    workspace: &Path,
    model: M,
    task: &str,
    profile: ModelProfile,
) -> CodingAgent<M> {
    let harness = Harness::builder()
        .world(FilesystemProvider)
        .default_profile(profile)
        .environment_discovery(false)
        .skill_discovery(SkillDiscoveryPolicy::explicit(Vec::new()))
        .build()
        .unwrap();
    harness
        .session(workspace, SessionOptions::new())
        .unwrap()
        .into_agent(model, task)
        .unwrap()
}
