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
    let mut failed_attempt = None;
    let (manifest, links, message, turn, attempt) = match event {
        SessionEvent::ModelAttemptPrepared(attempt) => {
            let id = put_model_attempt(transaction, attempt)?;
            (
                JournalEventManifest::ModelAttemptPrepared(id.clone()),
                vec![id.clone()],
                None,
                None,
                Some((attempt.id().clone(), id.clone())),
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
            failed_attempt = Some((failure.attempt_id.clone(), id.clone()));
            (
                JournalEventManifest::ModelAttemptFailed(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::EffectRecorded(event) => {
            let id = put_typed(
                transaction,
                "ansi.effect_event",
                "ansi.effect_event.v1",
                event,
                Vec::new(),
            )?;
            (
                JournalEventManifest::EffectRecorded(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::ContextTransformed(transform) => {
            let id = put_context_transform(transaction, transform)?;
            (
                JournalEventManifest::ContextTransformed(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::MessageAppended(message) => {
            let id = put_typed(
                transaction,
                "ansi.conversation_message",
                "ansi.conversation_message.v1",
                message,
                Vec::new(),
            )?;
            (
                JournalEventManifest::MessageAppended(id.clone()),
                vec![id.clone()],
                Some(id),
                None,
                None,
            )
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
                None,
                None,
                None,
            )
        }
        SessionEvent::TraceAppended(trace) => {
            let id = put_typed(
                transaction,
                "ansi.coding_trace_event",
                "ansi.coding_trace_event.v1",
                trace,
                Vec::new(),
            )?;
            (
                JournalEventManifest::TraceAppended(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::TurnRecorded(trace) => {
            let artifacts = put_turn(transaction, trace)?;
            (
                JournalEventManifest::TurnRecorded(artifacts.id.clone()),
                vec![artifacts.id.clone()],
                None,
                Some(artifacts),
                None,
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
                None,
                None,
                None,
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
                None,
                None,
                None,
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
            (
                JournalEventManifest::SkillActivated(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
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
                None,
                None,
                None,
            )
        }
        SessionEvent::TurnStarted(turn) => (
            JournalEventManifest::TurnStarted(*turn),
            Vec::new(),
            None,
            None,
            None,
        ),
        SessionEvent::StateChanged(state) => (
            JournalEventManifest::StateChanged(*state),
            Vec::new(),
            None,
            None,
            None,
        ),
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
        turn,
        attempt,
        failure: failed_attempt,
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
        let event = match manifest {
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
            JournalEventManifest::EffectRecorded(event) => SessionEvent::EffectRecorded(get_typed(
                store,
                &event,
                "ansi.effect_event",
                "ansi.effect_event.v1",
            )?),
            JournalEventManifest::ContextTransformed(transform) => {
                SessionEvent::ContextTransformed(get_typed(
                    store,
                    &transform,
                    "ansi.context_transform",
                    "ansi.context_transform.v1",
                )?)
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
            JournalEventManifest::TraceAppended(trace) => SessionEvent::TraceAppended(get_typed(
                store,
                &trace,
                "ansi.coding_trace_event",
                "ansi.coding_trace_event.v1",
            )?),
            JournalEventManifest::TurnRecorded(turn) => {
                SessionEvent::TurnRecorded(get_turn(store, &turn)?)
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
