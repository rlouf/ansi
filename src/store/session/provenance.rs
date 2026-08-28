use super::*;

pub(super) fn put_model_attempt(
    transaction: &StoreTransaction<'_>,
    attempt: &ModelAttempt,
) -> Result<ObjectId, SessionError> {
    let system = put_typed(
        transaction,
        "ansi.system_prompt",
        "ansi.system_prompt.v1",
        &attempt.request.system_prompt(),
        Vec::new(),
    )?;
    let conversation = put_conversation_prefix(transaction, attempt.request.conversation())?;
    let tools = put_values(
        transaction,
        attempt.request.tools(),
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let mut request_links = vec![system, conversation];
    request_links.extend(tools);
    let request = put_typed(
        transaction,
        "ansi.model_request",
        "ansi.model_request.v2",
        &attempt.request,
        request_links,
    )?;
    let action_domain = put_typed(
        transaction,
        "ansi.action_domain",
        "ansi.action_domain.v1",
        &attempt.action_domain,
        Vec::new(),
    )?;
    put_typed(
        transaction,
        "ansi.model_attempt",
        "ansi.model_attempt.v1",
        attempt,
        vec![request, action_domain],
    )
}

pub(super) fn put_context_transform(
    transaction: &StoreTransaction<'_>,
    transform: &ContextTransform,
) -> Result<ObjectId, SessionError> {
    let source = put_conversation_prefix(transaction, transform.source())?;
    let replacement = put_conversation_prefix(transaction, transform.replacement())?;
    put_typed(
        transaction,
        "ansi.context_transform",
        "ansi.context_transform.v1",
        transform,
        vec![source, replacement],
    )
}

pub(super) fn put_conversation_prefix(
    transaction: &StoreTransaction<'_>,
    conversation: &crate::provider::conversation::Conversation,
) -> Result<ObjectId, SessionError> {
    let messages = put_values(
        transaction,
        conversation.messages(),
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
    )?;
    put_typed(
        transaction,
        "ansi.conversation_prefix",
        "ansi.conversation_prefix.v1",
        &conversation.cursor(),
        messages,
    )
}

pub(super) fn get_model_attempt(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ModelAttempt, SessionError> {
    get_typed(store, id, "ansi.model_attempt", "ansi.model_attempt.v1")
}

pub(super) fn put_turn(
    transaction: &StoreTransaction<'_>,
    trace: &TurnTrace,
) -> Result<TurnArtifacts, SessionError> {
    let action_domain = put_typed(
        transaction,
        "ansi.action_domain",
        "ansi.action_domain.v1",
        &trace.action_domain,
        Vec::new(),
    )?;
    let surface = put_values(
        transaction,
        &trace.surface,
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let actions = put_values(transaction, &trace.actions, "ansi.action", "ansi.action.v1")?;
    let observations = put_values(
        transaction,
        &trace.observations,
        "ansi.observation",
        "ansi.observation.v1",
    )?;
    let mut executions = Vec::new();
    let mut execution_ids = Vec::new();
    for execution in &trace.executions {
        let action = put_typed(
            transaction,
            "ansi.action",
            "ansi.action.v1",
            &execution.action,
            Vec::new(),
        )?;
        let execution_observations = put_values(
            transaction,
            &execution.observations,
            "ansi.observation",
            "ansi.observation.v1",
        )?;
        let manifest = ExecutionManifest {
            tool_call_id: execution.tool_call_id.clone(),
            action: action.clone(),
            observations: execution_observations.clone(),
        };
        let mut execution_links = vec![action.clone()];
        execution_links.extend(execution_observations.iter().cloned());
        execution_ids.push(put_typed(
            transaction,
            "ansi.action_execution",
            "ansi.action_execution.v1",
            &manifest,
            execution_links,
        )?);
        executions.push(ExecutionArtifacts {
            tool_call_id: execution.tool_call_id.clone(),
            action,
            observations: execution_observations,
        });
    }
    let manifest = TurnManifest {
        turn: trace.turn,
        attempt_id: trace.attempt_id.clone(),
        conversation: trace.conversation.clone(),
        workspace_revision: trace.workspace_revision.clone(),
        action_domain: action_domain.clone(),
        surface: surface.clone(),
        schema_mode: trace.schema_mode,
        request_metadata: trace.request_metadata.clone(),
        assistant_message_index: trace.assistant_message_index,
        actions: actions.clone(),
        observations: observations.clone(),
        executions: execution_ids.clone(),
        usage: trace.usage.clone(),
        timing: trace.timing.clone(),
    };
    let mut links = vec![action_domain.clone()];
    links.extend(surface.iter().cloned());
    links.extend(actions.iter().cloned());
    links.extend(observations.iter().cloned());
    links.extend(execution_ids);
    let id = put_typed(
        transaction,
        "ansi.turn_trace",
        "ansi.turn_trace.v2",
        &manifest,
        links,
    )?;
    Ok(TurnArtifacts {
        trace: trace.clone(),
        id,
        executions,
    })
}

pub(super) fn get_turn(store: &ContentStore, id: &ObjectId) -> Result<TurnTrace, SessionError> {
    let manifest = get_typed::<TurnManifest>(store, id, "ansi.turn_trace", "ansi.turn_trace.v2")?;
    let action_domain = get_action_domain(store, &manifest.action_domain)?;
    let surface = get_values::<ModelToolDefinition>(
        store,
        &manifest.surface,
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let actions = get_values(store, &manifest.actions, "ansi.action", "ansi.action.v1")?;
    let observations = get_values(
        store,
        &manifest.observations,
        "ansi.observation",
        "ansi.observation.v1",
    )?;
    let mut executions = Vec::new();
    for execution in &manifest.executions {
        let execution = get_typed::<ExecutionManifest>(
            store,
            execution,
            "ansi.action_execution",
            "ansi.action_execution.v1",
        )?;
        executions.push(crate::runtime::trajectory::ActionExecutionTrace {
            tool_call_id: execution.tool_call_id,
            action: get_typed(store, &execution.action, "ansi.action", "ansi.action.v1")?,
            observations: get_values(
                store,
                &execution.observations,
                "ansi.observation",
                "ansi.observation.v1",
            )?,
        });
    }
    Ok(TurnTrace {
        turn: manifest.turn,
        attempt_id: manifest.attempt_id,
        conversation: manifest.conversation,
        workspace_revision: manifest.workspace_revision,
        action_domain,
        surface,
        schema_mode: manifest.schema_mode,
        request_metadata: manifest.request_metadata,
        assistant_message_index: manifest.assistant_message_index,
        actions,
        observations,
        executions,
        usage: manifest.usage,
        timing: manifest.timing,
    })
}

pub(super) fn put_user_actions(
    transaction: &StoreTransaction<'_>,
    actions: &[UserActionTrace],
) -> Result<Vec<ObjectId>, SessionError> {
    let mut ids = Vec::new();
    for action in actions {
        let (manifest, mut links) = match action {
            UserActionTrace::Semantic {
                action,
                observations,
                context_message_index,
            } => {
                let action = put_typed(
                    transaction,
                    "ansi.action",
                    "ansi.action.v1",
                    action,
                    Vec::new(),
                )?;
                let observations = put_values(
                    transaction,
                    observations,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?;
                let mut links = vec![action.clone()];
                links.extend(observations.iter().cloned());
                (
                    UserActionManifest::Semantic {
                        action,
                        observations,
                        context_message_index: *context_message_index,
                    },
                    links,
                )
            }
            UserActionTrace::UserShell {
                invocation,
                shell,
                exit_code,
                observations,
            } => {
                let observations = put_values(
                    transaction,
                    observations,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?;
                (
                    UserActionManifest::UserShell {
                        invocation: invocation.clone(),
                        shell: shell.clone(),
                        exit_code: *exit_code,
                        observations: observations.clone(),
                    },
                    observations,
                )
            }
        };
        ids.push(put_typed(
            transaction,
            "ansi.user_action_trace",
            "ansi.user_action_trace.v1",
            &manifest,
            std::mem::take(&mut links),
        )?);
    }
    Ok(ids)
}

pub(super) fn get_user_actions(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<Vec<UserActionTrace>, SessionError> {
    let mut actions = Vec::new();
    for id in ids {
        let manifest = get_typed::<UserActionManifest>(
            store,
            id,
            "ansi.user_action_trace",
            "ansi.user_action_trace.v1",
        )?;
        let action = match manifest {
            UserActionManifest::Semantic {
                action,
                observations,
                context_message_index,
            } => UserActionTrace::Semantic {
                action: get_typed(store, &action, "ansi.action", "ansi.action.v1")?,
                observations: get_values(
                    store,
                    &observations,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?,
                context_message_index,
            },
            UserActionManifest::UserShell {
                invocation,
                shell,
                exit_code,
                observations,
            } => UserActionTrace::UserShell {
                invocation,
                shell,
                exit_code,
                observations: get_values(
                    store,
                    &observations,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?,
            },
        };
        actions.push(action);
    }
    Ok(actions)
}

pub(super) fn put_model_response_provenance(
    transaction: &StoreTransaction<'_>,
    conversation: &[ObjectId],
    turn: &TurnArtifacts,
    attempt: &ObjectId,
) -> Result<(), SessionError> {
    let attempt_value = get_typed_from_transaction::<ModelAttempt>(
        transaction,
        attempt,
        "ansi.model_attempt",
        "ansi.model_attempt.v1",
    )?;
    if attempt_value.request.conversation().cursor() != turn.trace.conversation {
        return Err(session_error(
            "completed turn conversation does not match its model attempt",
        ));
    }
    let Some(response) = conversation.get(turn.trace.assistant_message_index) else {
        return Err(session_error("turn response index exceeds session history"));
    };
    put_derivation(
        transaction,
        "ModelResponse:v1",
        response.clone(),
        vec![attempt.clone()],
        &json!({
            "usage": turn.trace.usage,
            "timing": turn.trace.timing,
        }),
    )?;
    put_tool_provenance(transaction, conversation, turn, response)
}

pub(super) fn put_model_failure_provenance(
    transaction: &StoreTransaction<'_>,
    failure: &ObjectId,
    attempt: &ObjectId,
) -> Result<(), SessionError> {
    put_derivation(
        transaction,
        "ModelFailure:v1",
        failure.clone(),
        vec![attempt.clone()],
        &json!({}),
    )
}

pub(super) fn put_tool_provenance(
    transaction: &StoreTransaction<'_>,
    conversation: &[ObjectId],
    turn: &TurnArtifacts,
    response: &ObjectId,
) -> Result<(), SessionError> {
    let response_message = get_typed_from_transaction::<ConversationMessage>(
        transaction,
        response,
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
    )?;
    let ConversationMessage::Assistant(assistant) = response_message else {
        return Err(session_error(
            "model response object is not an assistant message",
        ));
    };
    let mut call_ids = BTreeMap::new();
    for (index, call) in assistant.tool_calls().iter().enumerate() {
        let call_id = put_typed(
            transaction,
            "ansi.tool_call",
            "ansi.tool_call.v1",
            call,
            vec![response.clone()],
        )?;
        put_derivation(
            transaction,
            "ToolCallProjection:v1",
            call_id.clone(),
            vec![response.clone()],
            &json!({"position": index}),
        )?;
        call_ids.insert(call.id().to_owned(), call_id.clone());
        let result_index = turn
            .trace
            .assistant_message_index
            .saturating_add(1)
            .saturating_add(index);
        if let Some(result) = conversation.get(result_index) {
            put_derivation(
                transaction,
                "ToolResultProjection:v1",
                result.clone(),
                vec![call_id],
                &json!({"position": index}),
            )?;
        }
    }
    for execution in &turn.executions {
        let Some(call_id) = call_ids.get(&execution.tool_call_id) else {
            return Err(session_error(format!(
                "action execution references unknown tool call {}",
                execution.tool_call_id
            )));
        };
        put_derivation(
            transaction,
            "ToolLowering:v1",
            execution.action.clone(),
            vec![call_id.clone()],
            &json!({"tool_call_id": execution.tool_call_id}),
        )?;
        for observation in &execution.observations {
            put_derivation(
                transaction,
                "WorldObservation:v1",
                observation.clone(),
                vec![execution.action.clone()],
                &json!({
                    "tool_call_id": execution.tool_call_id,
                    "turn": turn.trace.turn,
                }),
            )?;
        }
    }
    Ok(())
}
