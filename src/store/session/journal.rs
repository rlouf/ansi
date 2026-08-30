use super::*;

use std::collections::BTreeSet;

enum JournalHydration {
    Full,
    Omit,
}

pub(super) fn load_root(store: &ContentStore, root: String) -> Result<ObjectId, SessionError> {
    let root = root.parse().map_err(session_store_error)?;
    let _: serde_json::Value = get_typed(store, &root, ROOT_KIND, ROOT_SCHEMA)?;
    Ok(root)
}

pub(super) fn get_event_manifest(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<EventManifest, SessionError> {
    get_typed(store, id, EVENT_KIND, EVENT_SCHEMA)
}

pub(super) fn load_event_lineage(
    store: &ContentStore,
    index: &str,
    head: &ObjectId,
    root: &ObjectId,
) -> Result<BTreeMap<TranscriptEventId, TranscriptEntry>, SessionError> {
    let mut events = BTreeMap::new();
    let mut current = head.clone();
    while &current != root {
        let position = indexed_event_position(store, index, &current)?;
        let manifest = get_event_manifest(store, &current)?;
        let parent = match &manifest.parent {
            Some(parent) => Some(indexed_parent_event_id(store, index, parent, position)?),
            None => None,
        };
        let id = event_id_from_position(position)?;
        let entry = load_event_values(store, id, parent, &manifest, JournalHydration::Omit)?;
        if events.insert(id, entry).is_some() {
            return Err(session_error("session event lineage contains a cycle"));
        }
        let Some(parent) = manifest.parent else {
            break;
        };
        current = parent;
    }
    Ok(events)
}

pub(super) fn load_event_lineage_journals(
    store: &ContentStore,
    index: &str,
    head: &ObjectId,
    root: &ObjectId,
) -> Result<Vec<Vec<SessionEvent>>, SessionError> {
    let mut journals = Vec::new();
    let mut current = head.clone();
    while &current != root {
        let position = indexed_event_position(store, index, &current)?;
        let manifest = get_event_manifest(store, &current)?;
        let EventManifest {
            parent,
            turn: _turn,
            input: _input,
            output: _output,
            journal,
        } = manifest;
        journals.push(get_journal_events(store, &journal)?);
        let Some(parent) = parent else {
            break;
        };
        indexed_parent_event_id(store, index, &parent, position)?;
        current = parent;
    }
    journals.reverse();
    Ok(journals)
}

pub(super) fn verify_event_lineages(
    store: &ContentStore,
    index: &str,
    heads: &BTreeMap<String, ObjectId>,
    root: &ObjectId,
) -> Result<(), SessionError> {
    let mut verified = BTreeSet::new();
    for head in heads.values() {
        let mut current = head.clone();
        while &current != root {
            if verified.contains(&current) {
                break;
            }
            let position = indexed_event_position(store, index, &current)?;
            let manifest = get_event_manifest(store, &current)?;
            let parent = match &manifest.parent {
                Some(parent) => Some(indexed_parent_event_id(store, index, parent, position)?),
                None => None,
            };
            let id = event_id_from_position(position)?;
            load_event_values(store, id, parent, &manifest, JournalHydration::Full)?;
            verified.insert(current);
            let Some(parent) = manifest.parent else {
                break;
            };
            current = parent;
        }
    }
    Ok(())
}

pub(super) fn parent_object_id(
    transaction: &StoreTransaction<'_>,
    namespace: &str,
    parent: Option<TranscriptEventId>,
    persisted: usize,
    pending: &[ObjectId],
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
    if index < persisted {
        let id = transaction
            .index_object_at(namespace, index)
            .map_err(session_store_error)?;
        let Some(id) = id else {
            return Err(session_error("session parent object is missing"));
        };
        return Ok(id);
    }
    let index = index.saturating_sub(persisted);
    let Some(id) = pending.get(index) else {
        return Err(session_error("session parent object is missing"));
    };
    Ok(id.clone())
}

pub(super) fn indexed_event_id(
    store: &ContentStore,
    namespace: &str,
    target: &ObjectId,
) -> Result<TranscriptEventId, SessionError> {
    let position = indexed_event_position(store, namespace, target)?;
    event_id_from_position(position)
}

pub(super) fn indexed_event_object(
    store: &ContentStore,
    namespace: &str,
    event: TranscriptEventId,
) -> Result<ObjectId, SessionError> {
    let position = event_position(event)?;
    let id = store
        .index_object_at(namespace, position)
        .map_err(session_store_error)?;
    let Some(id) = id else {
        return Err(session_error(format!(
            "session event {} is not persisted",
            event.0
        )));
    };
    Ok(id)
}

fn indexed_event_position(
    store: &ContentStore,
    namespace: &str,
    target: &ObjectId,
) -> Result<usize, SessionError> {
    let position = store
        .index_position_of(namespace, target)
        .map_err(session_store_error)?;
    let Some(position) = position else {
        return Err(session_error(format!(
            "session ref points at unknown event {target}"
        )));
    };
    Ok(position)
}

fn indexed_parent_event_id(
    store: &ContentStore,
    namespace: &str,
    target: &ObjectId,
    child_position: usize,
) -> Result<TranscriptEventId, SessionError> {
    let position = indexed_event_position(store, namespace, target)?;
    if position >= child_position {
        return Err(session_error("session event parent is not an ancestor"));
    }
    event_id_from_position(position)
}

fn event_id_from_position(position: usize) -> Result<TranscriptEventId, SessionError> {
    let id = u64::try_from(position.saturating_add(1))
        .map_err(|error| session_error(format!("too many session events: {error}")))?;
    Ok(TranscriptEventId(id))
}

fn event_position(event: TranscriptEventId) -> Result<usize, SessionError> {
    let position = usize::try_from(event.0)
        .ok()
        .and_then(|position| position.checked_sub(1));
    let Some(position) = position else {
        return Err(session_error("session event identifier is invalid"));
    };
    Ok(position)
}

fn load_event_values(
    store: &ContentStore,
    id: TranscriptEventId,
    parent: Option<TranscriptEventId>,
    manifest: &EventManifest,
    hydration: JournalHydration,
) -> Result<TranscriptEntry, SessionError> {
    let EventManifest {
        parent: _parent,
        turn,
        input,
        output,
        journal,
    } = manifest;
    let agent_events = match hydration {
        JournalHydration::Full => get_journal_events(store, journal)?,
        JournalHydration::Omit => Vec::new(),
    };
    let input =
        get_typed::<SessionInput>(store, input, "ansi.session_input", "ansi.session_input.v1")?;
    let output =
        get_values::<RecordedOutput>(store, output, "ansi.repl_output", "ansi.repl_output.v1")?;
    Ok(TranscriptEntry {
        id,
        parent,
        turn: *turn,
        input,
        output,
        agent_events,
    })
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
) -> Result<Vec<SessionEvent>, SessionError> {
    let mut events = Vec::new();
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
    Ok(events)
}
