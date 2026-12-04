//! Executes one model tool call: parse, route, run, and record its effect.
//! Kept apart from the run loop so each stays readable on its own.

use std::collections::HashMap;

use ansi_journal::DraftEvent;
use serde_json::{Map, Value, json};

use crate::capability::CapabilityInvocation;
use crate::control::AgentProposal;
use crate::error::AgentRunError;
use crate::invocation::AgentInvocation;
use crate::model::{AbortSignal, Observation};
use crate::result::AgentRunResult;
use crate::trace::TraceBatch;

use super::capabilities::{CapabilitySet, Route, RouteKind};
use super::context_budget::context_budget_result;
use super::records::{
    EffectCompletionContext, EffectRecord, draft_with_invocation_context, effect_identity,
    effect_terminal_status, next_event_id, record_tool_call_trace, record_tool_result_trace,
    tool_draft,
};
use super::schema::schema_violation;
use super::tool_calls::{ParsedToolCall, ToolExecution, ToolOutcome};
use super::tool_results::{tool_error, tool_result_status, validated_tool_result};
use super::values::{
    control_handle, normalize_control_time, object, optional_text_param, text_param,
};
use super::{AgentRunner, RunAbort, TraceProjection};

impl<'a> AgentRunner<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn process_tool_call(
        &mut self,
        invocation: &AgentInvocation,
        capabilities: &CapabilitySet,
        tool_call: Value,
        index: usize,
        position: usize,
        assistant_event_id: Option<&str>,
        model_telemetry: Map<String, Value>,
        meter_line: Option<String>,
        result: &mut AgentRunResult,
        projection: &mut TraceProjection,
        effect_occurrences: &mut HashMap<String, usize>,
    ) -> Result<ToolOutcome, AgentRunError> {
        let parsed = ParsedToolCall::from_value(tool_call, index);
        let mut call_payload = object(json!({
            "tool_call_id": parsed.call_id,
            "name": parsed.name,
            "input": parsed.params,
            "_timeline_type": "tool_call",
        }));
        if parsed.function_present {
            call_payload.insert("status".to_owned(), Value::String("pending".to_owned()));
            call_payload.insert(
                "arguments".to_owned(),
                Value::String(parsed.arguments.clone()),
            );
        }
        let validation = capabilities.validate(&parsed);
        if let Ok(validated) = &validation {
            call_payload.insert(
                "capability_id".to_owned(),
                Value::String(validated.route.id.to_string()),
            );
        }
        let mut call_trace = TraceBatch::default();
        let call_object_id = record_tool_call_trace(
            &mut call_trace,
            &call_payload,
            projection.latest_assistant.as_deref(),
        )?;
        let delta = result.trace.merge_delta(call_trace);
        self.record_trace_delta(&delta)?;
        let call_event_id = parsed.call_id.clone();
        let call_draft = tool_draft(
            invocation,
            "ansi.tool_call.started",
            call_payload.clone(),
            &call_event_id,
            assistant_event_id,
        );
        let call_event_id = self.record_durable_draft(result, &call_event_id, call_draft)?;
        let capability_id = match &validation {
            Ok(validated) => Some(validated.route.id.clone()),
            Err(_rejection) => None,
        };
        self.observer.observe(Observation::ToolCallStarted {
            name: parsed.name.clone(),
            capability_id,
            input: parsed.params.clone(),
        });
        projection
            .tool_calls
            .insert(parsed.call_id.clone(), call_object_id.clone());

        let execution = match validation {
            Ok(validated) => {
                self.run_valid_tool(
                    invocation,
                    validated.route,
                    &parsed,
                    &validated.canonical_params,
                    position,
                    &call_event_id,
                    result,
                    effect_occurrences,
                )
                .await?
            }
            Err((code, message)) => ToolExecution {
                capability_id: None,
                tool_result: object(json!({
                    "ok": false,
                    "error": {"code": code, "message": message},
                })),
                stop: false,
                effect: None,
            },
        };

        let event_id = next_event_id(self.id_source)?;
        let status = tool_result_status(&execution.tool_result);
        self.observer.observe(Observation::ToolCallFinished {
            name: parsed.name.clone(),
            capability_id: execution.capability_id.clone(),
            status: status.to_owned(),
            result: execution.tool_result.clone(),
        });
        let mut tool_result = execution.tool_result;
        if let Some(meter) = meter_line {
            append_meter_content(&mut tool_result, meter);
        }
        let mut result_payload = object(json!({
            "tool_call_id": parsed.call_id,
            "status": status,
            "name": parsed.name,
            "result": tool_result,
            "_timeline_type": "tool_result",
        }));
        if let Some(capability_id) = execution.capability_id {
            result_payload.insert(
                "capability_id".to_owned(),
                Value::String(capability_id.to_string()),
            );
        }
        if !model_telemetry.is_empty() {
            result_payload.insert("model_telemetry".to_owned(), Value::Object(model_telemetry));
        }
        let event_type = if result_payload
            .get("result")
            .and_then(Value::as_object)
            .and_then(|value| value.get("ok"))
            == Some(&Value::Bool(false))
        {
            "ansi.tool_call.failed"
        } else {
            "ansi.tool_call.completed"
        };
        let mut result_trace = TraceBatch::default();
        let result_object_id =
            record_tool_result_trace(&mut result_trace, &result_payload, &call_object_id)?;
        let delta = result.trace.merge_delta(result_trace);
        self.record_trace_delta(&delta)?;
        let result_draft = tool_draft(
            invocation,
            event_type,
            result_payload.clone(),
            &event_id,
            assistant_event_id,
        );
        let event_id = self.record_durable_draft(result, &event_id, result_draft)?;
        projection
            .tool_results
            .insert(event_id.clone(), result_object_id);
        if let Some(effect) = execution.effect {
            let tool_result = result_payload
                .get("result")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let status = effect_terminal_status(effect.identity.semantics, &tool_result);
            self.record_effect(
                invocation,
                result,
                EffectRecord {
                    status,
                    identity: &effect.identity,
                    capability: &effect.capability,
                    caused_by: &call_event_id,
                    params: &effect.params,
                    result: Some(tool_result),
                },
            )?;
        }
        Ok(ToolOutcome {
            result_event_id: event_id,
            stop: execution.stop,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_valid_tool(
        &mut self,
        invocation: &AgentInvocation,
        route: &Route,
        parsed: &ParsedToolCall,
        canonical_params: &Map<String, Value>,
        position: usize,
        call_event_id: &str,
        result: &mut AgentRunResult,
        effect_occurrences: &mut HashMap<String, usize>,
    ) -> Result<ToolExecution, AgentRunError> {
        match &route.kind {
            RouteKind::External(capability) => {
                let capability = capability.as_ref();
                let effect = effect_identity(
                    invocation,
                    capability,
                    parsed,
                    canonical_params,
                    effect_occurrences,
                )?;
                if let Some(effect) = &effect {
                    self.record_effect(
                        invocation,
                        result,
                        EffectRecord {
                            status: "planned",
                            identity: effect,
                            capability,
                            caused_by: call_event_id,
                            params: canonical_params,
                            result: None,
                        },
                    )?;
                    self.record_effect(
                        invocation,
                        result,
                        EffectRecord {
                            status: "started",
                            identity: effect,
                            capability,
                            caused_by: call_event_id,
                            params: canonical_params,
                            result: None,
                        },
                    )?;
                }
                let effect_key = effect.as_ref().map(|effect| effect.key.clone());
                let tool_invocation = CapabilityInvocation {
                    capability_id: capability.id.clone(),
                    params: canonical_params.clone(),
                    base_directory: invocation.base_directory.clone(),
                    effect_key: effect_key.clone(),
                    event_id: Some(call_event_id.to_owned()),
                };
                let active_abort = RunAbort {
                    external: self.abort,
                    clock: self.clock,
                    deadline_ms: invocation.deadline_ms,
                };
                let tool_result = self
                    .tool_executor
                    .execute(&tool_invocation, &active_abort)
                    .await;
                let tool_result = match tool_result {
                    Ok(tool_result) => validated_tool_result(tool_result, capability),
                    Err(error) => {
                        let (code, message) = match active_abort.reason() {
                            Some(reason) => {
                                ("tool-aborted", format!("tool execution aborted: {reason}"))
                            }
                            None => ("tool-crashed", error.to_string()),
                        };
                        object(json!({
                            "ok": false,
                            "error": {"code": code, "message": message},
                        }))
                    }
                };
                let stop = tool_result.get("ok") == Some(&Value::Bool(true))
                    && tool_result.get("stop") == Some(&Value::Bool(true));
                let effect = effect.map(|identity| EffectCompletionContext {
                    identity,
                    capability: capability.clone(),
                    params: canonical_params.clone(),
                });
                Ok(ToolExecution {
                    capability_id: Some(capability.id.clone()),
                    tool_result,
                    stop,
                    effect,
                })
            }
            RouteKind::Wait => {
                let Some(queue_item_id) = &invocation.source_queue_item_id else {
                    return Ok(ToolExecution::control(
                        &route.id,
                        tool_error(
                            "missing-wait-source",
                            "the run does not have a source queue item",
                        ),
                        false,
                    ));
                };
                let handle = control_handle("wait_", queue_item_id, position);
                let event_type = text_param(canonical_params, "event_type");
                let fields = canonical_params
                    .get("fields")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let deadline = optional_text_param(canonical_params, "deadline");
                let deadline =
                    match normalize_control_time(deadline, "deadline", "invalid-wait-deadline") {
                        Ok(deadline) => deadline,
                        Err(error) => {
                            return Ok(ToolExecution::control(&route.id, error, false));
                        }
                    };
                result.proposals.push(AgentProposal::Wait {
                    handle: handle.clone(),
                    event_type,
                    fields,
                    deadline,
                    position,
                });
                Ok(ToolExecution::control(
                    &route.id,
                    object(json!({"ok": true, "handle": handle, "stop": true})),
                    true,
                ))
            }
            RouteKind::Publish => {
                let Some(queue_item_id) = &invocation.source_queue_item_id else {
                    return Ok(ToolExecution::control(
                        &route.id,
                        tool_error(
                            "missing-publish-source",
                            "the run does not have a source queue item",
                        ),
                        false,
                    ));
                };
                let event_type = text_param(canonical_params, "event_type");
                if !invocation.publishable_events.contains_key(&event_type) {
                    return Ok(ToolExecution::control(
                        &route.id,
                        tool_error(
                            "undeclared-event-type",
                            &format!("the agent does not list event '{event_type}' in publishes"),
                        ),
                        false,
                    ));
                }
                let payload = canonical_params
                    .get("payload")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let schema = &invocation.publishable_events[&event_type];
                if let Some(schema) = schema.as_object()
                    && let Some(violation) =
                        schema_violation(&Value::Object(payload.clone()), schema)
                {
                    return Ok(ToolExecution::control(
                        &route.id,
                        tool_error("invalid-event-payload", &violation.message),
                        false,
                    ));
                }
                let at = optional_text_param(canonical_params, "at");
                let at = match normalize_control_time(at, "at", "invalid-publish-time") {
                    Ok(at) => at,
                    Err(error) => {
                        return Ok(ToolExecution::control(&route.id, error, false));
                    }
                };
                let handle = control_handle("pub_", queue_item_id, position);
                result.proposals.push(AgentProposal::Publish {
                    handle: handle.clone(),
                    event_type,
                    payload,
                    at,
                    position,
                });
                Ok(ToolExecution::control(
                    &route.id,
                    object(json!({"ok": true, "handle": handle})),
                    false,
                ))
            }
            RouteKind::Cancel => {
                let Some(source_agent_id) = &invocation.source_agent_id else {
                    return Ok(ToolExecution::control(
                        &route.id,
                        tool_error(
                            "missing-cancel-source",
                            "the run does not have an authored agent session",
                        ),
                        false,
                    ));
                };
                let Some(source_session_id) = &invocation.source_session_id else {
                    return Ok(ToolExecution::control(
                        &route.id,
                        tool_error(
                            "missing-cancel-source",
                            "the run does not have an authored agent session",
                        ),
                        false,
                    ));
                };
                let handle = text_param(canonical_params, "handle");
                result.proposals.push(AgentProposal::Cancel {
                    handle: handle.clone(),
                    reason: optional_text_param(canonical_params, "reason"),
                    source_agent_id: source_agent_id.clone(),
                    source_session_id: source_session_id.clone(),
                    position,
                });
                Ok(ToolExecution::control(
                    &route.id,
                    object(json!({"ok": true, "handle": handle, "status": "requested"})),
                    false,
                ))
            }
            RouteKind::QueryContextBudget => Ok(ToolExecution::control(
                &route.id,
                context_budget_result(invocation, result)?,
                false,
            )),
        }
    }

    fn record_effect(
        &mut self,
        invocation: &AgentInvocation,
        run_result: &mut AgentRunResult,
        effect: EffectRecord<'_>,
    ) -> Result<(), AgentRunError> {
        let EffectRecord {
            status,
            identity,
            capability,
            caused_by,
            params,
            result,
        } = effect;
        let mut payload = object(json!({
            "effect_key": identity.key,
            "operation": capability.id,
            "semantics": identity.semantics,
            "scope": identity.scope,
            "queue_item_id": if identity.scope.starts_with("qi_") {
                Some(identity.scope.as_str())
            } else {
                None
            },
            "params": params,
            "status": status,
        }));
        if let Some(result) = result {
            payload.insert("result".to_owned(), Value::Object(result));
        }
        let event_type = format!("runtime.effect.{status}");
        let event_id = format!("{event_type}:{}", identity.key);
        let draft = draft_with_invocation_context(
            invocation,
            event_type.clone(),
            format!("capability:{}", capability.id),
            payload,
            Some(format!("{event_type}:{}", identity.key)),
            Some(caused_by.to_owned()),
        );
        self.record_durable_draft(run_result, &event_id, draft)?;
        Ok(())
    }

    pub(super) fn record_durable_draft(
        &mut self,
        result: &mut AgentRunResult,
        event_id: &str,
        draft: DraftEvent,
    ) -> Result<String, AgentRunError> {
        let retained_id = self
            .draft_recorder
            .record(event_id, &draft)
            .map_err(AgentRunError::Failed)?;
        result.events.push(draft);
        Ok(retained_id)
    }

    pub(super) fn record_trace_delta(&mut self, delta: &TraceBatch) -> Result<(), AgentRunError> {
        if delta.is_empty() {
            return Ok(());
        }
        self.draft_recorder
            .record_trace(delta)
            .map_err(AgentRunError::Failed)
    }
}

fn append_meter_content(result: &mut Map<String, Value>, meter: String) {
    let block = json!({"type": "text", "text": meter});
    match result.get_mut("content") {
        Some(Value::Array(items)) => items.push(block),
        _ => {
            result.insert("content".to_owned(), Value::Array(vec![block]));
        }
    }
}
