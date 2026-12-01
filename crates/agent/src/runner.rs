//! Model and capability state machine for one resolved invocation.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::capability::{Capability, CapabilityExecutor, DraftRecorder, IdSource};
use crate::error::{AgentError, AgentRunAborted, AgentRunError};
use crate::hooks::{PRE_FINISH_REJECTED_EVENT, PreFinishCheck, PreFinishDecision};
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
        }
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
            let outcome = self
                .process_tool_call(
                    invocation,
                    capabilities,
                    tool_call,
                    index,
                    position,
                    assistant_event_id.as_deref(),
                    telemetry,
                    result,
                    &mut state.projection,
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
        result.trace.merge(TraceBatch {
            objects,
            derivations,
        })?;
        self.record_trace(result)?;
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
        let assistant_object_id =
            record_model_trace(&mut result.trace, &prompt_object_id, &model_payload)?;
        self.record_trace(result)?;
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
    next_tool_position: usize,
    projection: TraceProjection,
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
