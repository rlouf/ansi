use super::*;

pub(super) fn load_root(store: &ContentStore, root: String) -> Result<ObjectId, SessionError> {
    let root = root.parse().map_err(session_store_error)?;
    let _: serde_json::Value = get_typed(store, &root, ROOT_KIND, ROOT_SCHEMA)?;
    Ok(root)
}

pub(super) fn load_events(
    store: &ContentStore,
    ids: &[ObjectId],
    load: SessionLoad,
) -> Result<(Vec<TranscriptEntry>, Vec<Vec<ObjectId>>), SessionError> {
    match load {
        SessionLoad::Full => {}
        SessionLoad::Catalog => return load_event_catalog(ids),
    }
    let mut events = Vec::new();
    let mut conversations = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        let Some(object) = store.get_object(id).map_err(session_store_error)? else {
            return Err(session_error(format!("object {id} is missing")));
        };
        if object.kind() != EVENT_KIND {
            return Err(session_error(format!(
                "object {id} has kind {}, expected {EVENT_KIND}",
                object.kind()
            )));
        }
        if object.schema() != EVENT_SCHEMA {
            return Err(session_error(format!(
                "object {id} has schema {}, expected {EVENT_SCHEMA}",
                object.schema()
            )));
        }
        let manifest = object
            .decode_cbor::<EventManifest>()
            .map_err(session_store_error)?;
        let (agent_events, messages) = get_journal_events(store, &manifest.journal)?;
        let parent_object = manifest.parent;
        let turn = manifest.turn;
        let input_id = manifest.input;
        let output_ids = manifest.output;
        let parent = match &parent_object {
            Some(parent) => Some(event_id_for_object(&ids[..index], parent)?),
            None => None,
        };
        let input = get_typed::<SessionInput>(
            store,
            &input_id,
            "ansi.session_input",
            "ansi.session_input.v1",
        )?;
        let mut output = Vec::new();
        for output_id in &output_ids {
            output.push(get_typed::<RecordedOutput>(
                store,
                output_id,
                "ansi.repl_output",
                "ansi.repl_output.v1",
            )?);
        }
        let mut conversation = parent_conversation(parent, &conversations)?;
        conversation.extend(messages);
        let event_number = u64::try_from(index.saturating_add(1))
            .map_err(|error| session_error(format!("too many session events: {error}")))?;
        events.push(TranscriptEntry {
            id: TranscriptEventId(event_number),
            parent,
            turn,
            input,
            output,
            agent_events,
        });
        conversations.push(conversation);
    }
    Ok((events, conversations))
}

pub(super) fn load_event_catalog(
    ids: &[ObjectId],
) -> Result<(Vec<TranscriptEntry>, Vec<Vec<ObjectId>>), SessionError> {
    let mut conversations = Vec::new();
    for _id in ids {
        conversations.push(Vec::new());
    }
    Ok((Vec::new(), conversations))
}

pub(super) fn parent_object_id(
    parent: Option<TranscriptEventId>,
    ids: &[ObjectId],
    root: &ObjectId,
) -> Result<ObjectId, SessionError> {
    let Some(parent) = parent else {
        return Ok(root.clone());
    };
    let index = usize::try_from(parent.0)
        .ok()
        .and_then(|value| value.checked_sub(1));
    let Some(index) = index else {
        return Err(session_error("session parent identifier is invalid"));
    };
    let Some(id) = ids.get(index) else {
        return Err(session_error("session parent object is missing"));
    };
    Ok(id.clone())
}

pub(super) fn parent_conversation(
    parent: Option<TranscriptEventId>,
    conversations: &[Vec<ObjectId>],
) -> Result<Vec<ObjectId>, SessionError> {
    let Some(parent) = parent else {
        return Ok(Vec::new());
    };
    let index = usize::try_from(parent.0)
        .ok()
        .and_then(|value| value.checked_sub(1));
    let Some(index) = index else {
        return Err(session_error("session parent identifier is invalid"));
    };
    let Some(conversation) = conversations.get(index) else {
        return Err(session_error("session parent conversation is missing"));
    };
    Ok(conversation.clone())
}

pub(super) fn event_id_for_object(
    ids: &[ObjectId],
    target: &ObjectId,
) -> Result<TranscriptEventId, SessionError> {
    for (index, id) in ids.iter().enumerate() {
        if id == target {
            let id = u64::try_from(index.saturating_add(1))
                .map_err(|error| session_error(format!("too many session events: {error}")))?;
            return Ok(TranscriptEventId(id));
        }
    }
    Err(session_error(format!(
        "session ref points at unknown event {target}"
    )))
}

pub(super) fn put_journal_event(
    transaction: &StoreTransaction<'_>,
    event: &SessionEvent,
) -> Result<JournalEventArtifacts, SessionError> {
    let mut message = None;
    let mut response_artifacts = None;
    let mut execution_artifacts = None;
    let mut attempt_artifacts = None;
    let mut failure_artifacts = None;
    let (manifest, links) = match event {
        SessionEvent::ModelAttemptPrepared(attempt) => {
            let id = put_model_attempt(transaction, attempt)?;
            attempt_artifacts = Some((attempt.id().clone(), id.clone()));
            (
                JournalEventManifest::ModelAttemptPrepared(id.clone()),
                vec![id.clone()],
            )
        }
        SessionEvent::ModelAttemptFailed(failure) => {
            let id = put_typed(
                transaction,
                "ansi.model_failure",
                "ansi.model_failure.v1",
                failure,
                Vec::new(),
            )?;
            failure_artifacts = Some((failure.attempt_id.clone(), id.clone()));
            (
                JournalEventManifest::ModelAttemptFailed(id.clone()),
                vec![id],
            )
        }
        SessionEvent::ModelResponded(response) => {
            let value = ConversationMessage::Assistant(response.message.clone());
            let id = put_typed(
                transaction,
                "ansi.conversation_message",
                "ansi.conversation_message.v1",
                &value,
                Vec::new(),
            )?;
            let manifest = ModelResponseManifest {
                attempt_id: response.attempt_id.clone(),
                message: id.clone(),
                usage: response.usage.clone(),
                timing: response.timing.clone(),
            };
            message = Some(id.clone());
            response_artifacts = Some(ModelResponseArtifacts {
                attempt_id: response.attempt_id.clone(),
                message: id.clone(),
                usage: response.usage.clone(),
                timing: response.timing.clone(),
            });
            (JournalEventManifest::ModelResponded(manifest), vec![id])
        }
        SessionEvent::ActionExecuted(execution) => {
            let (id, artifacts) = put_action_execution(transaction, execution)?;
            execution_artifacts = Some(artifacts);
            (JournalEventManifest::ActionExecuted(id.clone()), vec![id])
        }
        SessionEvent::EffectRecorded(event) => {
            let id = put_typed(
                transaction,
                "ansi.effect_event",
                "ansi.effect_event.v1",
                event,
                Vec::new(),
            )?;
            (JournalEventManifest::EffectRecorded(id.clone()), vec![id])
        }
        SessionEvent::ContextTransformed(transform) => {
            let id = put_context_transform(transaction, transform)?;
            (
                JournalEventManifest::ContextTransformed(id.clone()),
                vec![id],
            )
        }
        SessionEvent::MessageAppended(appended) => {
            let id = put_typed(
                transaction,
                "ansi.conversation_message",
                "ansi.conversation_message.v1",
                appended,
                Vec::new(),
            )?;
            message = Some(id.clone());
            (JournalEventManifest::MessageAppended(id.clone()), vec![id])
        }
        SessionEvent::KnowledgeObserved(observation) => {
            let id = put_typed(
                transaction,
                "ansi.observation",
                "ansi.observation.v1",
                observation,
                Vec::new(),
            )?;
            (
                JournalEventManifest::KnowledgeObserved(id.clone()),
                vec![id],
            )
        }
        SessionEvent::UserActionRecorded(action) => {
            let ids = put_user_actions(transaction, std::slice::from_ref(action))?;
            let Some(id) = ids.into_iter().next() else {
                return Err(session_error("user-action event produced no object"));
            };
            (
                JournalEventManifest::UserActionRecorded(id.clone()),
                vec![id],
            )
        }
        SessionEvent::SkillCatalogObserved(catalog) => {
            let id = put_typed(
                transaction,
                "ansi.skill_catalog",
                "ansi.skill_catalog.v1",
                catalog,
                Vec::new(),
            )?;
            (
                JournalEventManifest::SkillCatalogObserved(id.clone()),
                vec![id],
            )
        }
        SessionEvent::SkillActivated(activation) => {
            let id = put_typed(
                transaction,
                "ansi.skill_activation",
                "ansi.skill_activation.v1",
                activation,
                Vec::new(),
            )?;
            (JournalEventManifest::SkillActivated(id.clone()), vec![id])
        }
        SessionEvent::SkillResourceRead(resource) => {
            let id = put_typed(
                transaction,
                "ansi.skill_resource_read",
                "ansi.skill_resource_read.v1",
                resource,
                Vec::new(),
            )?;
            (
                JournalEventManifest::SkillResourceRead(id.clone()),
                vec![id],
            )
        }
        SessionEvent::TurnStarted(turn) => (JournalEventManifest::TurnStarted(*turn), Vec::new()),
        SessionEvent::StateChanged(state) => {
            (JournalEventManifest::StateChanged(*state), Vec::new())
        }
    };
    let id = put_typed(
        transaction,
        JOURNAL_EVENT_KIND,
        JOURNAL_EVENT_SCHEMA,
        &manifest,
        links,
    )?;
    Ok(JournalEventArtifacts {
        id,
        message,
        response: response_artifacts,
        execution: execution_artifacts,
        attempt: attempt_artifacts,
        failure: failure_artifacts,
    })
}

pub(super) fn get_journal_events(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<(Vec<SessionEvent>, Vec<ObjectId>), SessionError> {
    let mut events = Vec::new();
    let mut messages = Vec::new();
    for id in ids {
        let manifest =
            get_typed::<JournalEventManifest>(store, id, JOURNAL_EVENT_KIND, JOURNAL_EVENT_SCHEMA)?;
        let event =
            match manifest {
                JournalEventManifest::ModelAttemptPrepared(attempt) => {
                    SessionEvent::ModelAttemptPrepared(get_model_attempt(store, &attempt)?)
                }
                JournalEventManifest::ModelAttemptFailed(failure) => {
                    SessionEvent::ModelAttemptFailed(get_typed(
                        store,
                        &failure,
                        "ansi.model_failure",
                        "ansi.model_failure.v1",
                    )?)
                }
                JournalEventManifest::ModelResponded(response) => {
                    let message = get_typed::<ConversationMessage>(
                        store,
                        &response.message,
                        "ansi.conversation_message",
                        "ansi.conversation_message.v1",
                    )?;
                    let ConversationMessage::Assistant(message) = message else {
                        return Err(session_error(
                            "model response object is not an assistant message",
                        ));
                    };
                    messages.push(response.message);
                    SessionEvent::ModelResponded(ModelResponse {
                        attempt_id: response.attempt_id,
                        message,
                        usage: response.usage,
                        timing: response.timing,
                    })
                }
                JournalEventManifest::ActionExecuted(execution) => {
                    SessionEvent::ActionExecuted(get_action_execution(store, &execution)?)
                }
                JournalEventManifest::EffectRecorded(event) => SessionEvent::EffectRecorded(
                    get_typed(store, &event, "ansi.effect_event", "ansi.effect_event.v1")?,
                ),
                JournalEventManifest::ContextTransformed(transform) => {
                    SessionEvent::ContextTransformed(get_context_transform(store, &transform)?)
                }
                JournalEventManifest::MessageAppended(message) => {
                    let value = get_typed(
                        store,
                        &message,
                        "ansi.conversation_message",
                        "ansi.conversation_message.v1",
                    )?;
                    messages.push(message);
                    SessionEvent::MessageAppended(value)
                }
                JournalEventManifest::KnowledgeObserved(observation) => {
                    SessionEvent::KnowledgeObserved(get_typed(
                        store,
                        &observation,
                        "ansi.observation",
                        "ansi.observation.v1",
                    )?)
                }
                JournalEventManifest::UserActionRecorded(action) => {
                    let mut actions = get_user_actions(store, std::slice::from_ref(&action))?;
                    let Some(action) = actions.pop() else {
                        return Err(session_error("user-action event has no value"));
                    };
                    SessionEvent::UserActionRecorded(action)
                }
                JournalEventManifest::SkillCatalogObserved(catalog) => {
                    SessionEvent::SkillCatalogObserved(get_typed(
                        store,
                        &catalog,
                        "ansi.skill_catalog",
                        "ansi.skill_catalog.v1",
                    )?)
                }
                JournalEventManifest::SkillActivated(activation) => {
                    SessionEvent::SkillActivated(get_typed(
                        store,
                        &activation,
                        "ansi.skill_activation",
                        "ansi.skill_activation.v1",
                    )?)
                }
                JournalEventManifest::SkillResourceRead(resource) => {
                    SessionEvent::SkillResourceRead(get_typed(
                        store,
                        &resource,
                        "ansi.skill_resource_read",
                        "ansi.skill_resource_read.v1",
                    )?)
                }
                JournalEventManifest::TurnStarted(turn) => SessionEvent::TurnStarted(turn),
                JournalEventManifest::StateChanged(state) => SessionEvent::StateChanged(state),
            };
        events.push(event);
    }
    Ok((events, messages))
}
