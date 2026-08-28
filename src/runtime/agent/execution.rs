//! Executes lowered calls and records model-turn results.

use super::*;

impl<M, T> CodingAgent<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    pub(super) fn record_model_failure(
        &mut self,
        turn: usize,
        attempt: usize,
        maximum_attempts: usize,
        conversation: ConversationCursor,
        error: ModelError,
    ) -> Option<CodingAgentError> {
        let retryable = model_error_is_retryable(&error);
        self.session.record_infallible(SessionEvent::TraceAppended(
            CodingTraceEvent::ModelAttemptFailed {
                turn,
                attempt,
                conversation,
                retryable,
                error: error.to_string(),
            },
        ));
        if !retryable {
            return Some(CodingAgentError::Model(error));
        }
        if attempt >= maximum_attempts {
            return Some(CodingAgentError::ModelRetriesExhausted {
                attempts: attempt,
                last_error: error,
            });
        }
        None
    }

    pub(super) fn execute_presented_call(
        &mut self,
        call: &ToolCall,
        call_index: usize,
        attempt_id: &crate::runtime::trajectory::ModelAttemptId,
        assistant_message_index: usize,
        action_domain: &ActionDomain,
        sink: &mut dyn CodingAgentEventSink,
    ) -> ModelVisibleResult {
        if let Some(result) = self.execute_skill_call(call) {
            return result;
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
                        return ModelVisibleResult::error(
                            ModelResultErrorCode::InvalidArguments,
                            error.to_string(),
                        );
                    }
                };
                match authorize_invocation(lowered, action_domain, self.knowledge()) {
                    Ok(AuthorizedInvocation::Semantic(permit)) => {
                        let action = permit.into_action();
                        let refresh_after = match &action {
                            Action::Write(_) | Action::Edit(_) | Action::Bash(_) => true,
                            Action::Read(_) | Action::Glob(_) | Action::Search(_) => false,
                        };
                        sink.emit(CodingAgentEvent::ActionStarted(action.clone()));
                        self.turn_actions.push(action.clone());
                        let effect = effect_for_action(attempt_id, call, call_index, &action);
                        if let Some((id, retry_policy)) = &effect {
                            let planned = SessionEvent::EffectRecorded(EffectEvent::Planned {
                                id: id.clone(),
                                target: EffectTarget::Action(action.clone()),
                                retry_policy: retry_policy.clone(),
                            });
                            if let Err(error) = self.checkpoint_effect(planned, sink) {
                                return error;
                            }
                            let started = SessionEvent::EffectRecorded(EffectEvent::Started {
                                id: id.clone(),
                            });
                            if let Err(error) = self.checkpoint_effect(started, sink) {
                                return error;
                            }
                        }
                        let observation = match self.tools.execute_action(action.clone()) {
                            Ok(observation) => observation,
                            Err(error) => {
                                let error = error.to_string();
                                if let Some((id, _retry_policy)) = &effect {
                                    let failed =
                                        SessionEvent::EffectRecorded(EffectEvent::Failed {
                                            id: id.clone(),
                                            error: error.clone(),
                                        });
                                    if let Err(checkpoint) = self.checkpoint_effect(failed, sink) {
                                        return checkpoint;
                                    }
                                }
                                sink.emit(CodingAgentEvent::ExecutionFailed {
                                    error: error.clone(),
                                });
                                self.turn_executions.push(ActionExecutionTrace {
                                    tool_call_id: call.id().to_owned(),
                                    action,
                                    observations: Vec::new(),
                                });
                                return ModelVisibleResult::error(ModelResultErrorCode::Io, error);
                            }
                        };
                        self.session
                            .record_infallible(SessionEvent::KnowledgeObserved(
                                observation.clone(),
                            ));
                        sink.emit(CodingAgentEvent::Observation(observation.clone()));
                        self.turn_observations.push(observation.clone());
                        let mut execution_observations = vec![observation.clone()];
                        if refresh_after && let Ok(workspace) = self.tools.observe_world() {
                            let ambient =
                                crate::semantic::observation::Observation::WorkspaceObserved(
                                    workspace,
                                );
                            self.session
                                .record_infallible(SessionEvent::KnowledgeObserved(
                                    ambient.clone(),
                                ));
                            self.turn_observations.push(ambient.clone());
                            execution_observations.push(ambient);
                        }
                        self.turn_executions.push(ActionExecutionTrace {
                            tool_call_id: call.id().to_owned(),
                            action,
                            observations: execution_observations.clone(),
                        });
                        if let Some((id, _retry_policy)) = effect {
                            let completed = SessionEvent::EffectRecorded(EffectEvent::Completed {
                                id,
                                outcome: EffectOutcome::Observations(
                                    execution_observations.clone(),
                                ),
                            });
                            if let Err(error) = self.checkpoint_effect(completed, sink) {
                                return error;
                            }
                        }
                        render_observation(&observation, self.knowledge())
                    }
                    Ok(AuthorizedInvocation::Capability(invocation)) => {
                        sink.emit(CodingAgentEvent::CapabilityStarted(invocation.clone()));
                        let id = EffectId::for_model_tool_call(attempt_id, call.id(), call_index);
                        let retry_policy = self.tools.capability_retry_policy(&invocation);
                        let planned = SessionEvent::EffectRecorded(EffectEvent::Planned {
                            id: id.clone(),
                            target: EffectTarget::Capability(invocation.clone()),
                            retry_policy,
                        });
                        if let Err(error) = self.checkpoint_effect(planned, sink) {
                            return error;
                        }
                        let started =
                            SessionEvent::EffectRecorded(EffectEvent::Started { id: id.clone() });
                        if let Err(error) = self.checkpoint_effect(started, sink) {
                            return error;
                        }
                        let outcome = self.tools.execute_capability(invocation);
                        let error = outcome.error_code();
                        let terminal = if outcome.is_error() {
                            EffectEvent::Failed {
                                id,
                                error: outcome.content().to_owned(),
                            }
                        } else {
                            EffectEvent::Completed {
                                id,
                                outcome: EffectOutcome::Capability(outcome.clone()),
                            }
                        };
                        if let Err(error) =
                            self.checkpoint_effect(SessionEvent::EffectRecorded(terminal), sink)
                        {
                            return error;
                        }
                        sink.emit(CodingAgentEvent::CapabilityFinished { error });
                        self.surface.encode_result(binding_index, outcome)
                    }
                    Err(error) => ModelVisibleResult::error(
                        ModelResultErrorCode::InvalidArguments,
                        error.to_string(),
                    ),
                }
            }
            Ok(None) => ModelVisibleResult::error(
                ModelResultErrorCode::UnknownTool,
                format!(
                    "unsupported tool {}; profile {} does not expose it",
                    call.name(),
                    self.profile.identity().as_str()
                ),
            ),
            Err(error) => {
                ModelVisibleResult::error(ModelResultErrorCode::InvalidArguments, error.to_string())
            }
        }
    }

    fn checkpoint_effect(
        &mut self,
        event: SessionEvent,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<(), ModelVisibleResult> {
        self.session.record_infallible(event.clone());
        sink.checkpoint(&event).map_err(|message| {
            ModelVisibleResult::error(
                ModelResultErrorCode::Io,
                format!("could not durably record external effect: {message}"),
            )
        })
    }

    pub(super) fn refresh_knowledge(&mut self) -> Result<(), CodingAgentError> {
        let workspace =
            self.tools
                .observe_world()
                .map_err(|error| CodingAgentError::Observation {
                    code: ModelResultErrorCode::Io,
                    message: error.to_string(),
                })?;
        let ambient = crate::semantic::observation::Observation::WorkspaceObserved(workspace);
        self.session
            .record_infallible(SessionEvent::KnowledgeObserved(ambient.clone()));
        self.turn_observations.push(ambient);
        Ok(())
    }

    pub(super) fn record_turn(
        &mut self,
        turn: usize,
        conversation: ConversationCursor,
        compiled: CompiledSurface,
        completion: TurnCompletion,
    ) {
        let workspace_revision = compiled.action_domain().workspace_revision().cloned();
        self.session
            .record_infallible(SessionEvent::TurnRecorded(TurnTrace {
                turn,
                attempt_id: completion.attempt_id,
                conversation,
                workspace_revision,
                action_domain: compiled.action_domain().clone(),
                surface: compiled.definitions().to_vec(),
                schema_mode: compiled.mode(),
                request_metadata: completion.request_metadata,
                assistant_message_index: completion.assistant_message_index,
                actions: std::mem::take(&mut self.turn_actions),
                observations: std::mem::take(&mut self.turn_observations),
                executions: std::mem::take(&mut self.turn_executions),
                usage: completion.usage,
                timing: completion.timing,
            }));
    }
}

fn effect_for_action(
    attempt_id: &crate::runtime::trajectory::ModelAttemptId,
    call: &ToolCall,
    call_index: usize,
    action: &Action,
) -> Option<(EffectId, RetryPolicy)> {
    let retry_policy = action_retry_policy(action)?;
    Some((
        EffectId::for_model_tool_call(attempt_id, call.id(), call_index),
        retry_policy,
    ))
}

pub(super) fn action_retry_policy(action: &Action) -> Option<RetryPolicy> {
    match action {
        Action::Write(_write) => Some(RetryPolicy::ContentIdempotent),
        Action::Edit(_edit) => Some(RetryPolicy::ContentIdempotent),
        Action::Bash(_bash) => Some(RetryPolicy::Unsafe),
        Action::Read(_read) => None,
        Action::Glob(_glob) => None,
        Action::Search(_search) => None,
    }
}

fn model_error_is_retryable(error: &ModelError) -> bool {
    match error {
        ModelError::Transport { message: _message }
        | ModelError::MalformedResponse { message: _message }
        | ModelError::InvalidResponse { message: _message } => true,
        ModelError::HttpStatus {
            status,
            request_id: _request_id,
            message: _message,
        } => matches!(*status, 408 | 409 | 425 | 429 | 500..=599),
        ModelError::ResponseTooLarge { limit: _limit } => false,
        ModelError::Cancelled => false,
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
