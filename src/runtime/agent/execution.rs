//! Executes lowered calls and records model-turn results.

use super::*;

impl<M> CodingAgent<M>
where
    M: ConversationModel,
{
    pub(super) fn record_model_failure(
        &mut self,
        attempt_id: crate::runtime::trajectory::ModelAttemptId,
        output: Option<ModelOutputRecord>,
        attempt: usize,
        maximum_attempts: usize,
        error: ModelError,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<Option<CodingAgentError>, CodingAgentError> {
        let retryable = error.is_retryable();
        let output_id = output.as_ref().map(|output| output.id().clone());
        let mut events = Vec::new();
        if let Some(output) = output {
            events.push(SessionEvent::ModelOutputReceived(output));
        }
        events.push(SessionEvent::ModelAttemptFailed(ModelFailure {
            attempt_id,
            output_id,
            retryable,
            error: error.to_string(),
        }));
        self.commit_checkpointed(events, sink)?;
        if !retryable {
            return Ok(Some(CodingAgentError::Model(error)));
        }
        if attempt >= maximum_attempts {
            return Ok(Some(CodingAgentError::ModelRetriesExhausted {
                attempts: attempt,
                last_error: error,
            }));
        }
        Ok(None)
    }

    pub(super) fn execute_presented_call(
        &mut self,
        call: &ToolCall,
        call_index: usize,
        attempt_id: &crate::runtime::trajectory::ModelAttemptId,
        assistant_message_index: usize,
        action_domain: &ActionDomain,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<bool, CodingAgentError> {
        if let Some(result) = self.execute_skill_call(call) {
            return self.record_presented_result(call, result, Vec::new(), None, sink);
        }
        let decoded = if call.id().starts_with(TEXT_CALL_ID_PREFIX) {
            let text = match &self.conversation().messages()[assistant_message_index] {
                ConversationMessage::Assistant(message) => message.content(),
                ConversationMessage::User(_) | ConversationMessage::ToolResult(_) => "",
            };
            self.surface.decode_text(text)
        } else {
            self.surface.decode_call(call)
        };
        match decoded {
            Ok(Some(decoded)) => {
                let binding_index = decoded.binding_index();
                let lowered = lower_invocation(
                    decoded.into_invocation(),
                    self.knowledge(),
                    &self.workspace_root,
                );
                let lowered = match lowered {
                    Ok(lowered) => lowered,
                    Err(error) => {
                        let result = ModelVisibleResult::error(
                            ModelResultErrorCode::InvalidArguments,
                            error.to_string(),
                        );
                        return self.record_presented_result(call, result, Vec::new(), None, sink);
                    }
                };
                match authorize_invocation(lowered, action_domain, self.knowledge()) {
                    Ok(AuthorizedInvocation::Semantic(permit)) => self
                        .execute_semantic_presented_call(
                            permit.into_action(),
                            attempt_id,
                            call,
                            call_index,
                            sink,
                        ),
                    Ok(AuthorizedInvocation::Capability(invocation)) => self
                        .execute_capability_presented_call(
                            invocation,
                            binding_index,
                            attempt_id,
                            call,
                            call_index,
                            sink,
                        ),
                    Err(error) => {
                        let result = ModelVisibleResult::error(
                            ModelResultErrorCode::InvalidArguments,
                            error.to_string(),
                        );
                        self.record_presented_result(call, result, Vec::new(), None, sink)
                    }
                }
            }
            Ok(None) => {
                let result = ModelVisibleResult::error(
                    ModelResultErrorCode::UnknownTool,
                    format!(
                        "unsupported tool {}; profile {} does not expose it",
                        call.name(),
                        self.profile.identity().as_str()
                    ),
                );
                self.record_presented_result(call, result, Vec::new(), None, sink)
            }
            Err(error) => {
                let result = ModelVisibleResult::error(
                    ModelResultErrorCode::InvalidArguments,
                    error.to_string(),
                );
                self.record_presented_result(call, result, Vec::new(), None, sink)
            }
        }
    }

    fn execute_semantic_presented_call(
        &mut self,
        action: Action,
        attempt_id: &crate::runtime::trajectory::ModelAttemptId,
        call: &ToolCall,
        call_index: usize,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<bool, CodingAgentError> {
        let effect = self
            .environment
            .action_retry_policy(&action)
            .map(|retry_policy| {
                (
                    EffectId::for_model_tool_call(attempt_id.as_str(), call.id(), call_index),
                    retry_policy,
                )
            });
        if let Some((id, retry_policy)) = &effect {
            let events = vec![
                SessionEvent::EffectRecorded(EffectEvent::Planned {
                    id: id.clone(),
                    target: EffectTarget::Action(action.clone()),
                    retry_policy: retry_policy.clone(),
                }),
                SessionEvent::EffectRecorded(EffectEvent::Started { id: id.clone() }),
            ];
            self.commit_checkpointed(events, sink)?;
        }
        sink.emit(CodingAgentEvent::ActionStarted(action.clone()));
        let cancellation = sink.cancellation_token();
        let execution = match self
            .environment
            .execute_action(action.clone(), &cancellation)
        {
            Ok(execution) => execution,
            Err(error) => {
                let effect_id = effect.map(|(id, _retry_policy)| id);
                if let Some(id) = &effect_id {
                    self.commit_effect_outcome(
                        vec![SessionEvent::EffectRecorded(EffectEvent::Failed {
                            id: id.clone(),
                            error: error.to_string(),
                        })],
                        id.clone(),
                        sink,
                    )?;
                }
                sink.emit(CodingAgentEvent::ExecutionFailed {
                    error: error.to_string(),
                });
                return Err(CodingAgentError::Observation(error));
            }
        };
        let SettledExecution {
            observation,
            observations,
            mut events,
            refresh_error,
            knowledge: projected_knowledge,
        } = self.settle_execution(execution);
        events.push(SessionEvent::ActionExecuted(ActionExecution {
            attempt_id: attempt_id.clone(),
            tool_call_id: call.id().to_owned(),
            action,
            observations: observations.clone(),
            refresh_error: refresh_error.clone(),
        }));
        let effect_id = effect.map(|(id, _retry_policy)| id);
        if let Some(id) = &effect_id {
            events.push(SessionEvent::EffectRecorded(EffectEvent::Completed {
                id: id.clone(),
                outcome: EffectOutcome::Observations(observations.clone()),
            }));
        }
        let mut result = render_observation(&observation, &projected_knowledge);
        if let Some(error) = &refresh_error {
            result = result.append_notice(&format!(
                "The action completed, but workspace refresh failed: {error}"
            ));
        }
        let is_error = self.record_presented_result(call, result, events, effect_id, sink)?;
        for observation in observations {
            sink.emit(CodingAgentEvent::Observation(observation));
        }
        Ok(is_error)
    }

    fn execute_capability_presented_call(
        &mut self,
        invocation: ToolInvocation,
        binding_index: usize,
        attempt_id: &crate::runtime::trajectory::ModelAttemptId,
        call: &ToolCall,
        call_index: usize,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<bool, CodingAgentError> {
        let id = EffectId::for_model_tool_call(attempt_id.as_str(), call.id(), call_index);
        let retry_policy = self.environment.capability_retry_policy(&invocation);
        let events = vec![
            SessionEvent::EffectRecorded(EffectEvent::Planned {
                id: id.clone(),
                target: EffectTarget::Capability(invocation.clone()),
                retry_policy,
            }),
            SessionEvent::EffectRecorded(EffectEvent::Started { id: id.clone() }),
        ];
        self.commit_checkpointed(events, sink)?;
        sink.emit(CodingAgentEvent::CapabilityStarted(invocation.clone()));
        let outcome = self.environment.execute_capability(invocation);
        let error = outcome.error_code();
        let terminal = if outcome.is_error() {
            EffectEvent::Failed {
                id: id.clone(),
                error: outcome.content().to_owned(),
            }
        } else {
            EffectEvent::Completed {
                id: id.clone(),
                outcome: EffectOutcome::Capability(outcome.clone()),
            }
        };
        let result = self.surface.encode_result(binding_index, outcome);
        let is_error = self.record_presented_result(
            call,
            result,
            vec![SessionEvent::EffectRecorded(terminal)],
            Some(id),
            sink,
        )?;
        sink.emit(CodingAgentEvent::CapabilityFinished { error });
        Ok(is_error)
    }

    pub(super) fn record_presented_result(
        &mut self,
        call: &ToolCall,
        result: ModelVisibleResult,
        mut events: Vec<SessionEvent>,
        effect_id: Option<EffectId>,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<bool, CodingAgentError> {
        let is_error = result.is_error();
        let result =
            ToolResultMessage::new(call.id(), call.name(), result.into_content(), is_error);
        events.push(SessionEvent::MessageAppended(
            ConversationMessage::ToolResult(result),
        ));
        match effect_id {
            Some(effect_id) => self.commit_effect_outcome(events, effect_id, sink)?,
            None => self.session.record_batch(events)?,
        }
        Ok(is_error)
    }

    pub(super) fn observe_knowledge(&mut self) -> Result<Observation, CodingAgentError> {
        let workspace = self
            .environment
            .observe_world()
            .map_err(CodingAgentError::Observation)?;
        Ok(Observation::WorkspaceObserved(workspace))
    }
}

pub(super) fn render_user_action_context(
    action: &Action,
    observation: &Observation,
    knowledge: &KnowledgeState,
) -> String {
    let action = match action {
        Action::Bash(action) => format!("$ {}", action.command),
        Action::Read(action) => format!("manual read of {}", action.file),
        Action::Write(action) => format!("manual write: {:?}", action.target),
        Action::Edit(action) => format!("manual edit of {}", action.file),
        Action::Glob(action) => format!("manual glob for {}", action.pattern),
        Action::Search(action) => format!("manual search for {}", action.pattern),
    };
    let result = render_observation(observation, knowledge);
    format!(
        "The user executed this action directly in the shared workspace:\n{action}\n\nResult:\n{}",
        result.content()
    )
}
