use super::*;

pub(super) fn put_model_attempt(
    transaction: &StoreTransaction<'_>,
    attempt: &ModelAttempt,
) -> Result<ObjectId, SessionError> {
    let system = put_typed(
        transaction,
        "ansi.system_prompt",
        "ansi.system_prompt.v1",
        &attempt.request.prompt().system_prompt(),
        Vec::new(),
    )?;
    let conversation =
        put_conversation_prefix(transaction, attempt.request.prompt().conversation())?;
    let tools = put_values(
        transaction,
        attempt.request.prompt().tools(),
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let request_manifest = ModelRequestManifest {
        metadata: attempt.request.metadata().clone(),
        mode: attempt.request.mode(),
        system_prompt: system.clone(),
        conversation: conversation.clone(),
        tools: tools.clone(),
        payload: attempt.request.payload().clone(),
        payload_hash: attempt.request.payload_hash().to_owned(),
    };
    let mut request_links = vec![system, conversation];
    request_links.extend(tools);
    let request = put_typed(
        transaction,
        "ansi.model_request",
        MODEL_REQUEST_SCHEMA,
        &request_manifest,
        request_links,
    )?;
    let action_domain = put_typed(
        transaction,
        "ansi.action_domain",
        ACTION_DOMAIN_SCHEMA,
        &attempt.action_domain,
        Vec::new(),
    )?;
    let manifest = ModelAttemptManifest {
        id: attempt.id().clone(),
        turn: attempt.turn,
        number: attempt.number,
        action_domain: action_domain.clone(),
        schema_mode: attempt.schema_mode,
        skill_catalog_digest: attempt.skill_catalog_digest.clone(),
        active_skill_digests: attempt.active_skill_digests.clone(),
        request: request.clone(),
    };
    put_typed(
        transaction,
        "ansi.model_attempt",
        MODEL_ATTEMPT_SCHEMA,
        &manifest,
        vec![request, action_domain],
    )
}

pub(super) fn put_context_transform(
    transaction: &StoreTransaction<'_>,
    transform: &ContextTransform,
) -> Result<ObjectId, SessionError> {
    let source = put_conversation_prefix(transaction, transform.source())?;
    let replacement = put_conversation_prefix(transaction, transform.replacement())?;
    let manifest = ContextTransformManifest {
        id: transform.id().clone(),
        producer: transform.producer().to_owned(),
        version: transform.version().to_owned(),
        parameters: transform.parameters().clone(),
        source: source.clone(),
        replacement: replacement.clone(),
    };
    let id = put_typed(
        transaction,
        "ansi.context_transform",
        CONTEXT_TRANSFORM_SCHEMA,
        &manifest,
        vec![source.clone(), replacement.clone()],
    )?;
    put_derivation(
        transaction,
        &format!("{}:{}", transform.producer(), transform.version()),
        replacement,
        vec![source],
        transform.parameters(),
    )?;
    Ok(id)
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
    let manifest = ConversationPrefixManifest {
        cursor: conversation.cursor(),
        messages: messages.clone(),
    };
    put_typed(
        transaction,
        "ansi.conversation_prefix",
        CONVERSATION_PREFIX_SCHEMA,
        &manifest,
        messages,
    )
}

pub(super) fn get_model_attempt(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ModelAttempt, SessionError> {
    let (manifest, links) = get_typed_with_links::<ModelAttemptManifest>(
        store,
        id,
        "ansi.model_attempt",
        MODEL_ATTEMPT_SCHEMA,
    )?;
    verify_object_links(
        id,
        &links,
        &[manifest.request.clone(), manifest.action_domain.clone()],
    )?;
    let action_domain = get_action_domain(store, &manifest.action_domain)?;
    let request = get_model_request(store, &manifest.request)?;
    let attempt = ModelAttempt::new(
        manifest.turn,
        manifest.number,
        action_domain,
        manifest.schema_mode,
        manifest.skill_catalog_digest,
        manifest.active_skill_digests,
        request,
    );
    if attempt.id() != &manifest.id {
        return Err(session_error(format!(
            "model attempt {id} has an invalid attempt identifier"
        )));
    }
    Ok(attempt)
}

fn get_model_request(store: &ContentStore, id: &ObjectId) -> Result<ModelRequest, SessionError> {
    let (manifest, links) = get_typed_with_links::<ModelRequestManifest>(
        store,
        id,
        "ansi.model_request",
        MODEL_REQUEST_SCHEMA,
    )?;
    let mut expected_links = vec![
        manifest.system_prompt.clone(),
        manifest.conversation.clone(),
    ];
    expected_links.extend(manifest.tools.iter().cloned());
    verify_object_links(id, &links, &expected_links)?;
    let system_prompt = get_unlinked_typed::<String>(
        store,
        &manifest.system_prompt,
        "ansi.system_prompt",
        "ansi.system_prompt.v1",
    )?;
    let conversation = get_conversation_prefix(store, &manifest.conversation)?;
    let tools = get_unlinked_values::<ModelToolDefinition>(
        store,
        &manifest.tools,
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let prompt = crate::runtime::context::Prompt::new(system_prompt, conversation, tools);
    let request = ModelRequest::new(manifest.metadata, manifest.mode, prompt, manifest.payload);
    if request.payload_hash() != manifest.payload_hash {
        return Err(session_error(format!(
            "model request {id} has an invalid payload hash"
        )));
    }
    Ok(request)
}

pub(super) fn get_conversation_prefix(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<Conversation, SessionError> {
    let (manifest, links) = get_typed_with_links::<ConversationPrefixManifest>(
        store,
        id,
        "ansi.conversation_prefix",
        CONVERSATION_PREFIX_SCHEMA,
    )?;
    verify_object_links(id, &links, &manifest.messages)?;
    let messages = get_unlinked_values::<ConversationMessage>(
        store,
        &manifest.messages,
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
    )?;
    let conversation = Conversation::from_messages(messages)
        .map_err(|error| session_error(format!("invalid conversation prefix {id}: {error}")))?;
    if conversation.cursor() != manifest.cursor {
        return Err(session_error(format!(
            "conversation prefix {id} has an invalid cursor"
        )));
    }
    Ok(conversation)
}

pub(super) fn get_context_transform(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ContextTransform, SessionError> {
    let (manifest, links) = get_typed_with_links::<ContextTransformManifest>(
        store,
        id,
        "ansi.context_transform",
        CONTEXT_TRANSFORM_SCHEMA,
    )?;
    verify_object_links(
        id,
        &links,
        &[manifest.source.clone(), manifest.replacement.clone()],
    )?;
    let transform = ContextTransform::with_parameters(
        manifest.producer,
        manifest.version,
        manifest.parameters,
        get_conversation_prefix(store, &manifest.source)?,
        get_conversation_prefix(store, &manifest.replacement)?,
    );
    if transform.id() != &manifest.id {
        return Err(session_error(format!(
            "context transform {id} has an invalid transform identifier"
        )));
    }
    Ok(transform)
}

pub(super) fn put_action_execution(
    transaction: &StoreTransaction<'_>,
    execution: &ActionExecution,
) -> Result<(ObjectId, ExecutionArtifacts), SessionError> {
    let action = put_typed(
        transaction,
        "ansi.action",
        "ansi.action.v1",
        &execution.action,
        Vec::new(),
    )?;
    let observations = put_values(
        transaction,
        &execution.observations,
        "ansi.observation",
        OBSERVATION_SCHEMA,
    )?;
    let manifest = ActionExecutionManifest {
        attempt_id: execution.attempt_id.clone(),
        tool_call_id: execution.tool_call_id.clone(),
        action: action.clone(),
        observations: observations.clone(),
        refresh_error: execution.refresh_error.clone(),
    };
    let mut links = vec![action.clone()];
    links.extend(observations.iter().cloned());
    let id = put_typed(
        transaction,
        "ansi.action_execution",
        ACTION_EXECUTION_SCHEMA,
        &manifest,
        links,
    )?;
    let artifacts = ExecutionArtifacts {
        attempt_id: execution.attempt_id.clone(),
        tool_call_id: execution.tool_call_id.clone(),
        action,
        observations,
    };
    Ok((id, artifacts))
}

pub(super) fn get_action_execution(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ActionExecution, SessionError> {
    let (manifest, links) = get_typed_with_links::<ActionExecutionManifest>(
        store,
        id,
        "ansi.action_execution",
        ACTION_EXECUTION_SCHEMA,
    )?;
    let mut expected_links = vec![manifest.action.clone()];
    expected_links.extend(manifest.observations.iter().cloned());
    verify_object_links(id, &links, &expected_links)?;
    Ok(ActionExecution {
        attempt_id: manifest.attempt_id,
        tool_call_id: manifest.tool_call_id,
        action: get_unlinked_typed(store, &manifest.action, "ansi.action", "ansi.action.v1")?,
        observations: get_unlinked_values(
            store,
            &manifest.observations,
            "ansi.observation",
            OBSERVATION_SCHEMA,
        )?,
        refresh_error: manifest.refresh_error,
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
                    OBSERVATION_SCHEMA,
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
                    OBSERVATION_SCHEMA,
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
        let (manifest, links) = get_typed_with_links::<UserActionManifest>(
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
            } => {
                let mut expected_links = vec![action.clone()];
                expected_links.extend(observations.iter().cloned());
                verify_object_links(id, &links, &expected_links)?;
                UserActionTrace::Semantic {
                    action: get_unlinked_typed(store, &action, "ansi.action", "ansi.action.v1")?,
                    observations: get_unlinked_values(
                        store,
                        &observations,
                        "ansi.observation",
                        OBSERVATION_SCHEMA,
                    )?,
                    context_message_index,
                }
            }
            UserActionManifest::UserShell {
                invocation,
                shell,
                exit_code,
                observations,
            } => {
                verify_object_links(id, &links, &observations)?;
                UserActionTrace::UserShell {
                    invocation,
                    shell,
                    exit_code,
                    observations: get_unlinked_values(
                        store,
                        &observations,
                        "ansi.observation",
                        OBSERVATION_SCHEMA,
                    )?,
                }
            }
        };
        actions.push(action);
    }
    Ok(actions)
}

pub(super) fn put_model_output_provenance(
    transaction: &StoreTransaction<'_>,
    output: &ModelOutputArtifacts,
    attempt: &ObjectId,
) -> Result<(), SessionError> {
    let attempt_manifest = get_typed_from_transaction::<ModelAttemptManifest>(
        transaction,
        attempt,
        "ansi.model_attempt",
        MODEL_ATTEMPT_SCHEMA,
    )?;
    let output_manifest = get_typed_from_transaction::<ModelOutputManifest>(
        transaction,
        &output.object,
        "ansi.model_output",
        MODEL_OUTPUT_SCHEMA,
    )?;
    if attempt_manifest.id != output.attempt_id
        || output_manifest.id != output.id
        || output_manifest.attempt_id != output.attempt_id
    {
        return Err(session_error(
            "model output does not match its prepared attempt",
        ));
    }
    put_derivation(
        transaction,
        "ProviderGeneration:v1",
        output.object.clone(),
        vec![attempt.clone()],
        &json!({}),
    )
}

pub(super) fn put_model_response_provenance(
    transaction: &StoreTransaction<'_>,
    response: &ModelResponseArtifacts,
    attempt: &ObjectId,
) -> Result<BTreeMap<String, ToolCallArtifacts>, SessionError> {
    let attempt_manifest = get_typed_from_transaction::<ModelAttemptManifest>(
        transaction,
        attempt,
        "ansi.model_attempt",
        MODEL_ATTEMPT_SCHEMA,
    )?;
    if attempt_manifest.id != response.attempt_id {
        return Err(session_error(
            "model response does not match its prepared attempt",
        ));
    }
    let output_manifest = get_typed_from_transaction::<ModelOutputManifest>(
        transaction,
        &response.output,
        "ansi.model_output",
        MODEL_OUTPUT_SCHEMA,
    )?;
    if output_manifest.id != response.output_id || output_manifest.attempt_id != response.attempt_id
    {
        return Err(session_error(
            "model response does not match its provider output",
        ));
    }
    put_derivation(
        transaction,
        "AssistantAcceptance:v1",
        response.message.clone(),
        vec![response.output.clone()],
        &json!({"projection": response.projection}),
    )?;
    put_tool_call_provenance(transaction, &response.message)
}

pub(super) fn put_model_failure_provenance(
    transaction: &StoreTransaction<'_>,
    failure: &ObjectId,
    attempt: &ObjectId,
    output: Option<&ObjectId>,
) -> Result<(), SessionError> {
    let failure_value = get_typed_from_transaction::<ModelFailure>(
        transaction,
        failure,
        "ansi.model_failure",
        MODEL_FAILURE_SCHEMA,
    )?;
    let attempt_manifest = get_typed_from_transaction::<ModelAttemptManifest>(
        transaction,
        attempt,
        "ansi.model_attempt",
        MODEL_ATTEMPT_SCHEMA,
    )?;
    if attempt_manifest.id != failure_value.attempt_id {
        return Err(session_error(
            "model failure does not match its prepared attempt",
        ));
    }
    let mut inputs = vec![attempt.clone()];
    match (&failure_value.output_id, output) {
        (Some(output_id), Some(output)) => {
            let output_manifest = get_typed_from_transaction::<ModelOutputManifest>(
                transaction,
                output,
                "ansi.model_output",
                MODEL_OUTPUT_SCHEMA,
            )?;
            if &output_manifest.id != output_id
                || output_manifest.attempt_id != failure_value.attempt_id
            {
                return Err(session_error(
                    "model failure does not match its provider output",
                ));
            }
            inputs.push(output.clone());
        }
        (None, None) => {}
        (Some(_output_id), None) => {
            return Err(session_error(
                "model failure provider output link is inconsistent",
            ));
        }
        (None, Some(_output)) => {
            return Err(session_error(
                "model failure provider output link is inconsistent",
            ));
        }
    }
    put_derivation(
        transaction,
        "ModelFailure:v1",
        failure.clone(),
        inputs,
        &json!({}),
    )
}

pub(super) fn put_tool_result_provenance(
    transaction: &StoreTransaction<'_>,
    result: &ObjectId,
    call: &ToolCallArtifacts,
) -> Result<(), SessionError> {
    put_derivation(
        transaction,
        "ToolResultProjection:v1",
        result.clone(),
        vec![call.id.clone()],
        &json!({"position": call.position}),
    )
}

pub(super) fn put_action_execution_provenance(
    transaction: &StoreTransaction<'_>,
    execution: &ExecutionArtifacts,
    attempt: &ObjectId,
    call: &ToolCallArtifacts,
) -> Result<(), SessionError> {
    let attempt_manifest = get_typed_from_transaction::<ModelAttemptManifest>(
        transaction,
        attempt,
        "ansi.model_attempt",
        MODEL_ATTEMPT_SCHEMA,
    )?;
    if attempt_manifest.id != execution.attempt_id {
        return Err(session_error(
            "action execution does not match its prepared attempt",
        ));
    }
    put_derivation(
        transaction,
        "ToolLowering:v1",
        execution.action.clone(),
        vec![call.id.clone()],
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
                "turn": attempt_manifest.turn,
            }),
        )?;
    }
    Ok(())
}

fn put_tool_call_provenance(
    transaction: &StoreTransaction<'_>,
    response: &ObjectId,
) -> Result<BTreeMap<String, ToolCallArtifacts>, SessionError> {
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
    let mut calls = BTreeMap::new();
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
        calls.insert(
            call.id().to_owned(),
            ToolCallArtifacts {
                id: call_id,
                position: index,
            },
        );
    }
    Ok(calls)
}
