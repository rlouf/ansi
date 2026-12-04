//! Model and capability state machine for one resolved invocation.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::capability::{Capability, CapabilityExecutor, DraftRecorder, IdSource};
use crate::error::{AgentError, AgentRunAborted, AgentRunError};
use crate::hooks::{
    PRE_FINISH_REJECTED_EVENT, PreFinishCheck, PreFinishDecision, SESSION_STEERED_EVENT, SteerInbox,
};
use crate::invocation::AgentInvocation;
use crate::model::{AbortReason, AbortSignal, AgentObserver, Clock, ModelGateway, ModelRequest};
use crate::prompt::{ContextState, ContextStateProvider, PromptBuild, PromptInput, build_prompt};
use crate::result::{AgentRunResult, RunStopReason, StepName};
use crate::trace::{PromptTrace, TraceBatch};

mod capabilities;
mod context_budget;
mod records;
mod schema;
mod tool_calls;
mod tool_dispatch;
mod tool_results;
mod values;

use capabilities::CapabilitySet;
use records::{
    assistant_tool_calls, current_event_views, draft_with_invocation_context, model_draft,
    model_payload, next_event_id, record_model_trace, terminal_tool_result,
};
use tool_calls::tool_call_id;
use values::object;

/// Owns borrowed runtime services for one provider-neutral invocation.
pub struct AgentRunner<'a> {
    capabilities: &'a [Capability],
    model_gateway: &'a mut dyn ModelGateway,
    tool_executor: &'a mut dyn CapabilityExecutor,
    observer: &'a mut dyn AgentObserver,
    draft_recorder: &'a mut dyn DraftRecorder,
    id_source: &'a mut dyn IdSource,
    abort: &'a dyn AbortSignal,
    clock: &'a dyn Clock,
    pre_finish: Option<(&'a mut dyn PreFinishCheck, usize)>,
    context_state: Option<&'a mut dyn ContextStateProvider>,
    steer_inbox: Option<&'a mut dyn SteerInbox>,
    usage_meter: bool,
}

impl<'a> AgentRunner<'a> {
    /// Creates a runner around caller-owned runtime services.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        capabilities: &'a [Capability],
        model_gateway: &'a mut dyn ModelGateway,
        tool_executor: &'a mut dyn CapabilityExecutor,
        observer: &'a mut dyn AgentObserver,
        draft_recorder: &'a mut dyn DraftRecorder,
        id_source: &'a mut dyn IdSource,
        abort: &'a dyn AbortSignal,
        clock: &'a dyn Clock,
    ) -> Self {
        AgentRunner {
            capabilities,
            model_gateway,
            tool_executor,
            observer,
            draft_recorder,
            id_source,
            abort,
            clock,
            pre_finish: None,
            context_state: None,
            steer_inbox: None,
            usage_meter: false,
        }
    }

    /// Appends a concise one-line usage meter (`[meter] step ... | context ... | total ... | elapsed`)
    /// to the final tool result of each model step so the model can judge context pressure
    /// and spend without polling a separate status tool.
    pub fn with_usage_meter(mut self, enabled: bool) -> Self {
        self.usage_meter = enabled;
        self
    }

    /// Attaches an optional pre-finish gate evaluated before accepting a
    /// tool-less final answer, bounded to at most `max_retries` rejections.
    pub fn with_pre_finish_check(
        mut self,
        check: &'a mut dyn PreFinishCheck,
        max_retries: usize,
    ) -> Self {
        self.pre_finish = Some((check, max_retries));
        self
    }

    /// Attaches an optional context-state provider consulted before every model
    /// call so agent-driven compactions and pins take effect immediately on the
    /// next step of the same turn.
    pub fn with_context_state_provider(
        mut self,
        provider: &'a mut dyn ContextStateProvider,
    ) -> Self {
        self.context_state = Some(provider);
        self
    }

    /// Attaches an optional mid-turn steering inbox drained between model steps.
    pub fn with_steer_inbox(mut self, inbox: &'a mut dyn SteerInbox) -> Self {
        self.steer_inbox = Some(inbox);
        self
    }

    /// Executes one resolved invocation.
    ///
    /// # Errors
    ///
    /// Returns [`AgentRunError`] for a cooperative abort or a boundary failure.
    pub async fn run(
        mut self,
        invocation: &AgentInvocation,
    ) -> Result<AgentRunResult, AgentRunError> {
        let capabilities = CapabilitySet::new(invocation, self.capabilities)?;
        let mut result = AgentRunResult::default();
        let mut state = RunState {
            next_model_caused_by: invocation.caused_by.clone(),
            started_ms: if self.usage_meter {
                self.clock.now_millis()
            } else {
                0
            },
            ..RunState::default()
        };
        loop {
            if !state.pending_tool_calls.is_empty() {
                let control = self
                    .run_pending_tool_batch(invocation, &capabilities, &mut result, &mut state)
                    .await?;
                match control {
                    RunLoopControl::Continue => continue,
                    RunLoopControl::Finish => return Ok(result),
                    RunLoopControl::Abort { reason, caused_by } => {
                        return self.abort_run(invocation, result, reason, caused_by);
                    }
                }
            }
            if state.model_calls >= invocation.max_model_calls {
                result.stop_reason = Some(RunStopReason::MaxModelCalls);
                result.steps.push(StepName::FinishRun);
                return Ok(result);
            }
            result.steps.push(StepName::CheckAbort);
            if let Some(reason) = self.abort_reason(invocation) {
                return self.abort_run(invocation, result, reason, state.next_model_caused_by);
            }
            let control = self
                .run_model_turn(invocation, &capabilities, &mut result, &mut state)
                .await?;
            match control {
                RunLoopControl::Continue => {}
                RunLoopControl::Finish => return Ok(result),
                RunLoopControl::Abort { reason, caused_by } => {
                    return self.abort_run(invocation, result, reason, caused_by);
                }
            }
        }
    }

    async fn run_pending_tool_batch(
        &mut self,
        invocation: &AgentInvocation,
        capabilities: &CapabilitySet,
        result: &mut AgentRunResult,
        state: &mut RunState,
    ) -> Result<RunLoopControl, AgentRunError> {
        let tool_calls = std::mem::take(&mut state.pending_tool_calls);
        let batch_len = tool_calls.len();
        let model_telemetry = std::mem::take(&mut state.pending_model_telemetry);
        let assistant_event_id = state.pending_tool_parent_id.take();
        for (index, tool_call) in tool_calls.into_iter().enumerate() {
            result.steps.push(StepName::CheckAbort);
            if let Some(reason) = self.abort_reason(invocation) {
                return Ok(RunLoopControl::Abort {
                    reason,
                    caused_by: state.next_model_caused_by.clone(),
                });
            }
            let position = state.next_tool_position;
            state.next_tool_position += 1;
            let call_id = tool_call_id(&tool_call, index);
            if terminal_tool_result(&result.events, &call_id).is_some() {
                result.steps.push(StepName::RecordCapabilityResult);
                state.next_model_caused_by = None;
                continue;
            }
            result.steps.push(StepName::RecordCapabilityCall);
            result.steps.push(StepName::ExecuteCapability);
            let telemetry = if index == 0 {
                model_telemetry.clone()
            } else {
                Map::new()
            };
            let meter_line = if self.usage_meter && index + 1 == batch_len {
                let elapsed_ms = self
                    .clock
                    .now_millis()
                    .saturating_sub(state.started_ms)
                    .max(0);
                Some(state.meter.format_line(state.model_calls, elapsed_ms))
            } else {
                None
            };
            let outcome = self
                .process_tool_call(
                    invocation,
                    capabilities,
                    tool_call,
                    index,
                    position,
                    assistant_event_id.as_deref(),
                    telemetry,
                    meter_line,
                    result,
                    &mut state.projection,
                    &mut state.effect_occurrences,
                )
                .await?;
            result.steps.push(StepName::RecordCapabilityResult);
            state.next_model_caused_by = Some(outcome.result_event_id.clone());
            if let Some(reason) = self.abort_reason(invocation) {
                return Ok(RunLoopControl::Abort {
                    reason,
                    caused_by: Some(outcome.result_event_id),
                });
            }
            if outcome.stop {
                result.stop_reason = Some(RunStopReason::ToolStop);
                result.steps.push(StepName::FinishRun);
                return Ok(RunLoopControl::Finish);
            }
        }
        Ok(RunLoopControl::Continue)
    }

    async fn run_model_turn(
        &mut self,
        invocation: &AgentInvocation,
        capabilities: &CapabilitySet,
        result: &mut AgentRunResult,
        state: &mut RunState,
    ) -> Result<RunLoopControl, AgentRunError> {
        let _steered = self.drain_steer_inbox(invocation, result, state)?;
        result.steps.push(StepName::BuildPrompt);
        let current_events = current_event_views(&result.events, &state.projection);
        let context_state = match self.context_state.as_mut() {
            Some(provider) => provider.context_state()?,
            None => ContextState::default(),
        };
        let prompt = build_prompt(
            &PromptInput {
                objective: invocation.objective.clone(),
                timeline: invocation.timeline.clone(),
                system: invocation.system_prompt.clone(),
                allowed_capabilities: capabilities.allowed_ids.clone(),
                context: invocation.context.clone(),
                tools: capabilities.descriptors.clone(),
                tool_choice: invocation.tool_choice.clone(),
                max_tokens: invocation.max_tokens,
                selected_model: invocation.model_name.clone(),
                thinking: invocation.thinking.clone(),
                temperature: invocation.temperature,
                timeline_tail_limit: invocation.timeline_tail_limit,
                current_events,
                content_components: Vec::new(),
                transform: invocation.prompt_transform.clone(),
                context_state,
            },
            &invocation.environment,
        )?;
        self.observer.context_prepared(&prompt, invocation)?;
        let PromptBuild {
            components: _components,
            model_input,
            request_payload: _request_payload,
            prompt_object_id,
            component_object_ids: _component_object_ids,
            objects,
            derivations,
        } = prompt;
        let delta = result.trace.merge_delta(TraceBatch {
            objects,
            derivations,
        });
        self.record_trace_delta(&delta)?;
        result.steps.push(StepName::CallModel);
        let active_abort = RunAbort {
            external: self.abort,
            clock: self.clock,
            deadline_ms: invocation.deadline_ms,
        };
        let output = self
            .model_gateway
            .generate(
                &model_input,
                &ModelRequest {
                    api: invocation.model_api.clone(),
                    model: invocation.model_name.clone(),
                    url: invocation.model_url.clone(),
                    thinking: invocation.thinking.clone(),
                    session_id: invocation.model_session_id.clone(),
                },
                self.observer,
                &active_abort,
            )
            .await;
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                if let Some(reason) = active_abort.reason() {
                    return Ok(RunLoopControl::Abort {
                        reason,
                        caused_by: state.next_model_caused_by.clone(),
                    });
                }
                return Err(error.into());
            }
        };
        result.steps.push(StepName::RecordAssistant);
        if !output.telemetry.is_empty() {
            state.meter.record(&output.telemetry);
            result.telemetry = output.telemetry.clone();
            result.model_telemetry_calls.push(output.telemetry.clone());
        }
        result.prompt_traces.push(PromptTrace {
            prompt_object_id: prompt_object_id.clone(),
            assistant_message_object_id: None,
        });
        if self.abort.reason() == Some(AbortReason::Cancelled) {
            return Ok(RunLoopControl::Abort {
                reason: AbortReason::Cancelled,
                caused_by: state.next_model_caused_by.clone(),
            });
        }
        let event_id = next_event_id(self.id_source)?;
        let model_payload = model_payload(&output.message, &prompt_object_id);
        let mut model_trace = TraceBatch::default();
        let assistant_object_id =
            record_model_trace(&mut model_trace, &prompt_object_id, &model_payload)?;
        let delta = result.trace.merge_delta(model_trace);
        self.record_trace_delta(&delta)?;
        let draft = model_draft(
            invocation,
            model_payload.clone(),
            &event_id,
            state.next_model_caused_by.clone(),
        );
        let event_id = self.record_durable_draft(result, &event_id, draft)?;
        state.projection.models.insert(
            event_id.clone(),
            (prompt_object_id.clone(), assistant_object_id.clone()),
        );
        state.projection.latest_assistant = Some(assistant_object_id.clone());
        let Some(prompt_trace) = result.prompt_traces.last_mut() else {
            return Err(AgentError::trace("model response is missing its prompt trace").into());
        };
        prompt_trace.assistant_message_object_id = Some(assistant_object_id);
        state.model_calls += 1;
        let tool_calls = assistant_tool_calls(&output.message);
        if tool_calls.is_empty() {
            let proposed_answer = output
                .message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some((check, max_retries)) = self.pre_finish.as_mut()
                && state.pre_finish_rejections < *max_retries
            {
                let max_retries = *max_retries;
                let decision = check.check(&proposed_answer, &active_abort)?;
                if let Some(reason) = active_abort.reason() {
                    return Ok(RunLoopControl::Abort {
                        reason,
                        caused_by: Some(event_id),
                    });
                }
                if let PreFinishDecision::Reject { feedback } = decision {
                    state.pre_finish_rejections += 1;
                    let attempt = state.pre_finish_rejections;
                    let rejection_id = next_event_id(self.id_source)?;
                    let content = if feedback.trim().is_empty() {
                        format!(
                            "Pre-finish hook rejected the proposed answer (attempt {attempt} of {max_retries}). Address the verification failure before finishing."
                        )
                    } else {
                        format!(
                            "Pre-finish hook rejected the proposed answer (attempt {attempt} of {max_retries}):\n{feedback}"
                        )
                    };
                    let draft = draft_with_invocation_context(
                        invocation,
                        PRE_FINISH_REJECTED_EVENT.to_owned(),
                        invocation.event_source.clone(),
                        object(json!({
                            "_timeline_type": "user_message",
                            "role": "user",
                            "content": content,
                            "feedback": feedback,
                            "attempt": attempt,
                            "max_retries": max_retries,
                        })),
                        Some(format!("{PRE_FINISH_REJECTED_EVENT}:{rejection_id}")),
                        Some(event_id),
                    );
                    let recorded_id = self.record_durable_draft(result, &rejection_id, draft)?;
                    state.next_model_caused_by = Some(recorded_id);
                    return Ok(RunLoopControl::Continue);
                }
            }
            if self.drain_steer_inbox(invocation, result, state)? > 0 {
                return Ok(RunLoopControl::Continue);
            }
            if let Some(schema) = &invocation.output_schema {
                match validate_structured_output(&proposed_answer, schema) {
                    Ok(parsed) => {
                        result.structured_output = Some(parsed);
                    }
                    Err(reason) => {
                        const MAX_OUTPUT_RETRIES: usize = 2;
                        if state.output_schema_rejections < MAX_OUTPUT_RETRIES {
                            state.output_schema_rejections += 1;
                            let attempt = state.output_schema_rejections;
                            let rejection_id = next_event_id(self.id_source)?;
                            let content = format!(
                                "Final answer did not match the required JSON output schema (attempt {attempt} of {MAX_OUTPUT_RETRIES}): {reason}\nReturn ONLY a valid JSON document matching the schema."
                            );
                            let draft = draft_with_invocation_context(
                                invocation,
                                "ansi.agent.output_rejected".to_owned(),
                                invocation.event_source.clone(),
                                object(json!({
                                    "_timeline_type": "user_message",
                                    "role": "user",
                                    "content": content,
                                    "error": reason,
                                    "attempt": attempt,
                                })),
                                Some(format!("ansi.agent.output_rejected:{rejection_id}")),
                                Some(event_id),
                            );
                            let recorded_id =
                                self.record_durable_draft(result, &rejection_id, draft)?;
                            state.next_model_caused_by = Some(recorded_id);
                            return Ok(RunLoopControl::Continue);
                        }
                        return Err(AgentError::model(format!(
                            "final answer failed output schema validation after {MAX_OUTPUT_RETRIES} retries: {reason}"
                        ))
                        .into());
                    }
                }
            }
            result.final_answer = proposed_answer;
            result.answer_streamed = output.streamed_content;
            result.stop_reason = Some(RunStopReason::Finished);
            result.steps.push(StepName::FinishRun);
            return Ok(RunLoopControl::Finish);
        }
        state.pending_tool_calls = tool_calls;
        state.pending_model_telemetry = output.telemetry;
        state.pending_tool_parent_id = Some(event_id);
        Ok(RunLoopControl::Continue)
    }

    fn drain_steer_inbox(
        &mut self,
        invocation: &AgentInvocation,
        result: &mut AgentRunResult,
        state: &mut RunState,
    ) -> Result<usize, AgentRunError> {
        let Some(inbox) = self.steer_inbox.as_mut() else {
            return Ok(0);
        };
        let messages = inbox.drain()?;
        let count = messages.len();
        for msg in messages {
            let steer_id = next_event_id(self.id_source)?;
            let caused_by = msg
                .event_id
                .clone()
                .or_else(|| state.next_model_caused_by.clone());
            let draft = draft_with_invocation_context(
                invocation,
                SESSION_STEERED_EVENT.to_owned(),
                invocation.event_source.clone(),
                object(json!({
                    "_timeline_type": "user_message",
                    "role": "user",
                    "content": msg.content,
                    "steered_event_type": msg.event_type,
                    "steered_from_event_id": msg.event_id,
                })),
                Some(format!("{SESSION_STEERED_EVENT}:{steer_id}")),
                caused_by,
            );
            let recorded_id = self.record_durable_draft(result, &steer_id, draft)?;
            state.next_model_caused_by = Some(recorded_id);
        }
        Ok(count)
    }

    fn abort_reason(&self, invocation: &AgentInvocation) -> Option<AbortReason> {
        RunAbort {
            external: self.abort,
            clock: self.clock,
            deadline_ms: invocation.deadline_ms,
        }
        .reason()
    }

    fn abort_run(
        &mut self,
        invocation: &AgentInvocation,
        mut result: AgentRunResult,
        reason: AbortReason,
        caused_by: Option<String>,
    ) -> Result<AgentRunResult, AgentRunError> {
        result.steps.push(StepName::AbortRun);
        let draft = draft_with_invocation_context(
            invocation,
            "ansi.turn.failed".to_owned(),
            invocation.event_source.clone(),
            object(json!({
                "_timeline_type": "turn_aborted",
                "reason": reason.to_string(),
                "content": format!("(turn aborted: {})", reason.to_string().replace('_', " ")),
            })),
            None,
            caused_by,
        );
        let event_id = format!(
            "ansi.turn.failed:{}",
            invocation.run_id.as_deref().unwrap_or("agent")
        );
        self.record_durable_draft(&mut result, &event_id, draft)?;
        Err(AgentRunError::Aborted(Box::new(AgentRunAborted {
            reason,
            result,
        })))
    }
}

struct RunAbort<'a> {
    external: &'a dyn AbortSignal,
    clock: &'a dyn Clock,
    deadline_ms: Option<i64>,
}

impl AbortSignal for RunAbort<'_> {
    fn reason(&self) -> Option<AbortReason> {
        if let Some(reason) = self.external.reason() {
            return Some(reason);
        }
        let deadline_ms = self.deadline_ms?;
        if self.clock.now_millis() >= deadline_ms {
            Some(AbortReason::DeadlineExceeded)
        } else {
            None
        }
    }
}

#[derive(Default)]
struct RunState {
    pending_tool_calls: Vec<Value>,
    pending_model_telemetry: Map<String, Value>,
    pending_tool_parent_id: Option<String>,
    next_model_caused_by: Option<String>,
    model_calls: usize,
    pre_finish_rejections: usize,
    output_schema_rejections: usize,
    next_tool_position: usize,
    started_ms: i64,
    meter: UsageMeter,
    projection: TraceProjection,
    effect_occurrences: HashMap<String, usize>,
}

#[derive(Default)]
struct UsageMeter {
    latest_context_tokens: Option<u64>,
    total_input_tokens: u64,
    total_cached_tokens: u64,
    total_output_tokens: u64,
}

impl UsageMeter {
    fn record(&mut self, telemetry: &Map<String, Value>) {
        let usage = telemetry
            .get("usage")
            .and_then(Value::as_object)
            .unwrap_or(telemetry);
        let input = usage
            .get("input_tokens")
            .or_else(|| usage.get("prompt_tokens"))
            .and_then(Value::as_u64);
        let cached = usage
            .get("cached_tokens")
            .or_else(|| usage.get("cache_read_input_tokens"))
            .or_else(|| {
                usage
                    .get("input_tokens_details")
                    .and_then(|details| details.get("cached_tokens"))
            })
            .or_else(|| {
                usage
                    .get("prompt_tokens_details")
                    .and_then(|details| details.get("cached_tokens"))
            })
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output = usage
            .get("output_tokens")
            .or_else(|| usage.get("completion_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if let Some(input_tokens) = input {
            self.latest_context_tokens = Some(input_tokens);
            self.total_input_tokens = self.total_input_tokens.saturating_add(input_tokens);
        }
        self.total_cached_tokens = self.total_cached_tokens.saturating_add(cached);
        self.total_output_tokens = self.total_output_tokens.saturating_add(output);
    }

    fn format_line(&self, step: usize, elapsed_ms: i64) -> String {
        let elapsed_secs = elapsed_ms as f64 / 1000.0;
        let elapsed = if elapsed_secs >= 60.0 {
            format!("{:.1}m", elapsed_secs / 60.0)
        } else {
            format!("{elapsed_secs:.1}s")
        };
        match self.latest_context_tokens {
            Some(ctx) => format!(
                "[meter] step {step} | context {ctx} tok | total in {} (cached {}) out {} | {elapsed} elapsed",
                self.total_input_tokens, self.total_cached_tokens, self.total_output_tokens
            ),
            None => format!("[meter] step {step} | {elapsed} elapsed"),
        }
    }
}

fn validate_structured_output(raw: &str, schema: &Map<String, Value>) -> Result<Value, String> {
    let trimmed = strip_json_fence(raw.trim());
    let parsed: Value =
        serde_json::from_str(trimmed).map_err(|error| format!("invalid JSON: {error}"))?;
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&Value::Object(schema.clone()))
        .map_err(|error| format!("invalid output schema: {error}"))?;
    if let Err(error) = validator.validate(&parsed) {
        return Err(error.to_string());
    }
    Ok(parsed)
}

fn strip_json_fence(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("```") else {
        return text;
    };
    let Some((_lang, body)) = rest.split_once('\n') else {
        return text;
    };
    body.trim_end()
        .strip_suffix("```")
        .map(str::trim)
        .unwrap_or(text)
}

enum RunLoopControl {
    Continue,
    Finish,
    Abort {
        reason: AbortReason,
        caused_by: Option<String>,
    },
}

#[derive(Default)]
struct TraceProjection {
    models: HashMap<String, (String, String)>,
    tool_calls: HashMap<String, String>,
    tool_results: HashMap<String, String>,
    latest_assistant: Option<String>,
}
