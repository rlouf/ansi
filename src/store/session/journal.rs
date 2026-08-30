use super::*;

use std::collections::BTreeSet;

#[cfg(test)]
use std::cell::Cell;

#[cfg(test)]
thread_local! {
    static REPLAY_LIVE_JOURNALS: Cell<usize> = const { Cell::new(0) };
    static REPLAY_PEAK_JOURNALS: Cell<usize> = const { Cell::new(0) };
    static REPLAY_HYDRATED_JOURNALS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(super) struct ReplayJournalGuard;

#[cfg(test)]
impl ReplayJournalGuard {
    pub(super) fn begin() -> Self {
        REPLAY_HYDRATED_JOURNALS.set(REPLAY_HYDRATED_JOURNALS.get().saturating_add(1));
        let live = REPLAY_LIVE_JOURNALS.get().saturating_add(1);
        REPLAY_LIVE_JOURNALS.set(live);
        REPLAY_PEAK_JOURNALS.set(REPLAY_PEAK_JOURNALS.get().max(live));
        Self
    }
}

#[cfg(test)]
impl Drop for ReplayJournalGuard {
    fn drop(&mut self) {
        REPLAY_LIVE_JOURNALS.set(REPLAY_LIVE_JOURNALS.get().saturating_sub(1));
    }
}

#[cfg(test)]
pub(super) fn reset_replay_journal_metrics() {
    REPLAY_LIVE_JOURNALS.set(0);
    REPLAY_PEAK_JOURNALS.set(0);
    REPLAY_HYDRATED_JOURNALS.set(0);
}

#[cfg(test)]
pub(super) fn replay_journal_metrics() -> (usize, usize, usize) {
    (
        REPLAY_LIVE_JOURNALS.get(),
        REPLAY_PEAK_JOURNALS.get(),
        REPLAY_HYDRATED_JOURNALS.get(),
    )
}

#[derive(Deserialize)]
struct PersistedAttemptManifest {
    id: ModelAttemptId,
    turn: usize,
    number: usize,
    action_domain: ObjectId,
    request: ObjectId,
}

#[derive(Deserialize)]
struct PersistedOutputManifest {
    id: ModelOutputId,
    attempt_id: ModelAttemptId,
    message: ObjectId,
    provider_response: Option<ObjectId>,
}

#[derive(Deserialize)]
struct PersistedFailureManifest {
    attempt_id: ModelAttemptId,
    output_id: Option<ModelOutputId>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PersistedActionManifest {
    Read,
    Search,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct PersistedEffectId {
    id: crate::effect::EffectId,
}

#[derive(Deserialize)]
#[serde(tag = "state", content = "payload", rename_all = "snake_case")]
enum PersistedEffectManifest {
    Planned(PersistedEffectId),
    Started(PersistedEffectId),
    Completed(PersistedEffectId),
    Failed(PersistedEffectId),
    Ambiguous(PersistedEffectId),
}

pub(super) fn load_root(
    store: &ContentStore,
    root: String,
    namespace: &SessionNamespace,
) -> Result<ObjectId, SessionError> {
    let root = root.parse().map_err(session_store_error)?;
    let (manifest, links) =
        get_typed_with_links::<SessionRootManifest>(store, &root, ROOT_KIND, ROOT_SCHEMA)?;
    verify_object_links(&root, &links, &[])?;
    let SessionRootManifest {
        version,
        workspace_root,
    } = manifest;
    if version != ROOT_MANIFEST_VERSION {
        return Err(session_error(format!(
            "unsupported session workspace version {version}; expected {ROOT_MANIFEST_VERSION}"
        )));
    }
    if workspace_root != namespace.workspace_root {
        return Err(session_error(
            "session workspace root does not match its namespace",
        ));
    }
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
        let manifest = get_event_manifest(store, &current)?;
        let id = validate_indexed_event(store, index, &current, &manifest)?;
        let parent = match &manifest.parent {
            Some(parent) => Some(indexed_parent_event_id(store, index, parent, id)?),
            None => None,
        };
        let entry = load_event_values(store, id, parent, &manifest)?;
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

pub(super) fn load_event_lineage_journal_ids(
    store: &ContentStore,
    index: &str,
    head: &ObjectId,
    root: &ObjectId,
) -> Result<Vec<Vec<ObjectId>>, SessionError> {
    let mut journals = Vec::new();
    let mut current = head.clone();
    while &current != root {
        let manifest = get_event_manifest(store, &current)?;
        let id = validate_indexed_event(store, index, &current, &manifest)?;
        let EventManifest {
            id: _id,
            parent,
            turn: _turn,
            input: _input,
            output: _output,
            journal,
        } = manifest;
        journals.push(journal);
        let Some(parent) = parent else {
            break;
        };
        indexed_parent_event_id(store, index, &parent, id)?;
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
    for head in heads.values() {
        let mut lineage = Vec::new();
        let mut seen = BTreeSet::new();
        let mut current = head.clone();
        while &current != root {
            if !seen.insert(current.clone()) {
                return Err(session_error("session event lineage contains a cycle"));
            }
            let manifest = get_event_manifest(store, &current)?;
            let id = validate_indexed_event(store, index, &current, &manifest)?;
            lineage.push(current.clone());
            let Some(parent) = manifest.parent else {
                break;
            };
            indexed_parent_event_id(store, index, &parent, id)?;
            current = parent;
        }
        lineage.reverse();
        verify_event_lineage(store, index, &lineage)?;
    }
    Ok(())
}

fn verify_event_lineage(
    store: &ContentStore,
    index: &str,
    lineage: &[ObjectId],
) -> Result<(), SessionError> {
    let mut projection = crate::runtime::session::SessionProjection::from_parts(
        Conversation::empty(),
        crate::semantic::knowledge::KnowledgeState::new(),
        Vec::new(),
        0,
        AgentState::AwaitingUser,
    );
    let mut expected_turn = 1_u64;
    for object_id in lineage {
        let manifest = get_event_manifest(store, object_id)?;
        let id = validate_indexed_event(store, index, object_id, &manifest)?;
        let parent = match &manifest.parent {
            Some(parent) => Some(indexed_parent_event_id(store, index, parent, id)?),
            None => None,
        };
        load_event_values(store, id, parent, &manifest)?;
        if let Some(turn) = manifest.turn {
            if turn != expected_turn {
                return Err(session_error(
                    "session transcript turn does not follow its parent",
                ));
            }
            expected_turn = expected_turn
                .checked_add(1)
                .ok_or_else(|| session_error("session transcript turn overflow"))?;
        }
        let events = get_journal_events(store, &manifest.journal)?;
        drop(events);
        let facts = get_persisted_projection_facts(store, &manifest.journal)?;
        let mut fact_turns = facts.iter().filter_map(|fact| match fact {
            PersistedProjectionFact::TurnStarted(turn) => Some(*turn),
            _fact => None,
        });
        let fact_turn = fact_turns.next();
        if fact_turns.next().is_some()
            || manifest.turn != fact_turn.and_then(|turn| u64::try_from(turn).ok())
        {
            return Err(session_error(
                "session transcript turn does not match its runtime journal",
            ));
        }
        for fact in &facts {
            projection
                .apply_persisted_fact(fact)
                .map_err(|error| session_error(format!("invalid session replay: {error}")))?;
        }
    }
    Ok(())
}

pub(super) fn verify_runtime_checkpoint_replay(
    store: &ContentStore,
    index: &str,
    head: &ObjectId,
    root: &ObjectId,
    base_cursor: usize,
    journal: &[ObjectId],
) -> Result<(), SessionError> {
    let lineage = load_event_lineage_journal_ids(store, index, head, root)?;
    let mut projection = crate::runtime::session::SessionProjection::from_parts(
        Conversation::empty(),
        crate::semantic::knowledge::KnowledgeState::new(),
        Vec::new(),
        0,
        AgentState::AwaitingUser,
    );
    let mut cursor = 0_usize;
    for ids in &lineage {
        let facts = get_persisted_projection_facts(store, ids)?;
        cursor = cursor
            .checked_add(facts.len())
            .ok_or_else(|| session_error("session journal cursor overflow"))?;
        for fact in &facts {
            projection
                .apply_persisted_fact(fact)
                .map_err(|error| session_error(format!("invalid session replay: {error}")))?;
        }
    }
    if cursor != base_cursor {
        return Err(session_error(
            "runtime checkpoint cursor does not match its base lineage",
        ));
    }
    let events = get_journal_events(store, journal)?;
    drop(events);
    let facts = get_persisted_projection_facts(store, journal)?;
    for fact in &facts {
        projection
            .apply_persisted_fact(fact)
            .map_err(|error| session_error(format!("invalid runtime checkpoint: {error}")))?;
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
    let manifest = get_event_manifest(store, target)?;
    validate_indexed_event(store, namespace, target, &manifest)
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
    let manifest = get_event_manifest(store, &id)?;
    let stored_event = validate_indexed_event(store, namespace, &id, &manifest)?;
    if stored_event != event {
        return Err(session_error(format!(
            "session event {} occupies the index position for event {}",
            stored_event.0, event.0
        )));
    }
    Ok(id)
}

fn validate_indexed_event(
    store: &ContentStore,
    namespace: &str,
    target: &ObjectId,
    manifest: &EventManifest,
) -> Result<TranscriptEventId, SessionError> {
    let position = event_position(manifest.id)?;
    let indexed = store
        .index_object_at(namespace, position)
        .map_err(session_store_error)?;
    if indexed.as_ref() != Some(target) {
        return Err(session_error(format!(
            "session event {} is not indexed at its declared position",
            manifest.id.0
        )));
    }
    Ok(manifest.id)
}

pub(super) fn indexed_parent_event_id(
    store: &ContentStore,
    namespace: &str,
    target: &ObjectId,
    child: TranscriptEventId,
) -> Result<TranscriptEventId, SessionError> {
    let parent = indexed_event_id(store, namespace, target)?;
    if parent.0 >= child.0 {
        return Err(session_error("session event parent is not an ancestor"));
    }
    Ok(parent)
}

pub(super) fn event_position(event: TranscriptEventId) -> Result<usize, SessionError> {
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
) -> Result<TranscriptEntry, SessionError> {
    let EventManifest {
        id: _manifest_id,
        parent: _parent,
        turn,
        input,
        output,
        journal: _journal,
    } = manifest;
    let agent_events = Vec::new();
    let input = get_unlinked_typed::<SessionInput>(
        store,
        input,
        "ansi.session_input",
        "ansi.session_input.v1",
    )?;
    let output = get_unlinked_values::<RecordedOutput>(
        store,
        output,
        "ansi.repl_output",
        "ansi.repl_output.v1",
    )?;
    Ok(TranscriptEntry {
        id,
        parent,
        turn: *turn,
        input,
        output,
        agent_events,
    })
}

fn put_model_output(
    transaction: &StoreTransaction<'_>,
    output: &ModelOutputRecord,
    attempt: &ObjectId,
) -> Result<ObjectId, SessionError> {
    let message = put_typed(
        transaction,
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
        &ConversationMessage::Assistant(output.message.clone()),
        Vec::new(),
    )?;
    let provider_response = match &output.provider_response {
        Some(response) => Some(put_typed(
            transaction,
            "ansi.provider_response",
            PROVIDER_RESPONSE_SCHEMA,
            response,
            Vec::new(),
        )?),
        None => None,
    };
    let manifest = ModelOutputManifest {
        id: output.id().clone(),
        attempt_id: output.attempt_id.clone(),
        message: message.clone(),
        usage: output.usage.clone(),
        timing: output.timing.clone(),
        provider_response: provider_response.clone(),
    };
    let mut links = vec![attempt.clone(), message];
    if let Some(provider_response) = provider_response {
        links.push(provider_response);
    }
    put_typed(
        transaction,
        "ansi.model_output",
        MODEL_OUTPUT_SCHEMA,
        &manifest,
        links,
    )
}

fn get_model_output(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ModelOutputRecord, SessionError> {
    let (manifest, links) = get_typed_with_links::<ModelOutputManifest>(
        store,
        id,
        "ansi.model_output",
        MODEL_OUTPUT_SCHEMA,
    )?;
    let Some(attempt) = links.first() else {
        return Err(session_error("model output has no prepared attempt link"));
    };
    let attempt_manifest = get_persisted_attempt(store, attempt)?;
    if attempt_manifest.id != manifest.attempt_id {
        return Err(session_error(
            "model output does not match its prepared attempt",
        ));
    }
    let mut expected_links = vec![attempt.clone(), manifest.message.clone()];
    if let Some(provider_response) = &manifest.provider_response {
        expected_links.push(provider_response.clone());
    }
    verify_object_links(id, &links, &expected_links)?;
    let message = get_unlinked_typed::<ConversationMessage>(
        store,
        &manifest.message,
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
    )?;
    let ConversationMessage::Assistant(message) = message else {
        return Err(session_error(
            "model output object is not an assistant message",
        ));
    };
    let provider_response = match manifest.provider_response {
        Some(response) => Some(get_unlinked_typed::<ProviderResponseArtifact>(
            store,
            &response,
            "ansi.provider_response",
            PROVIDER_RESPONSE_SCHEMA,
        )?),
        None => None,
    };
    let output = ModelOutputRecord::new(
        manifest.attempt_id,
        ModelOutput {
            message,
            usage: manifest.usage,
            timing: manifest.timing,
            provider_response,
        },
    );
    if output.id() != &manifest.id {
        return Err(session_error(format!(
            "model output {id} has an invalid output identifier"
        )));
    }
    Ok(output)
}

pub(super) fn put_journal_event(
    transaction: &StoreTransaction<'_>,
    event: &SessionEvent,
    attempts: &BTreeMap<ModelAttemptId, ObjectId>,
    outputs: &BTreeMap<ModelOutputId, ObjectId>,
) -> Result<(ObjectId, JournalEventArtifacts), SessionError> {
    let (manifest, links, artifacts) = match event {
        SessionEvent::ModelAttemptPrepared(attempt) => {
            let id = put_model_attempt(transaction, attempt)?;
            (
                JournalEventManifest::ModelAttemptPrepared(id.clone()),
                vec![id.clone()],
                JournalEventArtifacts::ModelAttempt {
                    attempt_id: attempt.id().clone(),
                    object: id,
                },
            )
        }
        SessionEvent::ModelOutputReceived(output) => {
            let Some(attempt) = attempts.get(&output.attempt_id) else {
                return Err(session_error("model output has no prepared attempt"));
            };
            let id = put_model_output(transaction, output, attempt)?;
            let artifacts = ModelOutputArtifacts {
                id: output.id().clone(),
                attempt_id: output.attempt_id.clone(),
                object: id.clone(),
            };
            (
                JournalEventManifest::ModelOutputReceived(id.clone()),
                vec![id],
                JournalEventArtifacts::ModelOutput(artifacts),
            )
        }
        SessionEvent::ModelAttemptFailed(failure) => {
            let Some(attempt) = attempts.get(&failure.attempt_id) else {
                return Err(session_error("model failure has no prepared attempt"));
            };
            let mut links = vec![attempt.clone()];
            if let Some(output_id) = &failure.output_id {
                let Some(output) = outputs.get(output_id) else {
                    return Err(session_error(
                        "model failure references unknown model output",
                    ));
                };
                links.push(output.clone());
            }
            let id = put_typed(
                transaction,
                "ansi.model_failure",
                MODEL_FAILURE_SCHEMA,
                failure,
                links,
            )?;
            (
                JournalEventManifest::ModelAttemptFailed(id.clone()),
                vec![id.clone()],
                JournalEventArtifacts::ModelFailure {
                    attempt_id: failure.attempt_id.clone(),
                    output_id: failure.output_id.clone(),
                    object: id,
                },
            )
        }
        SessionEvent::ModelResponded(response) => {
            let Some(_attempt) = attempts.get(&response.attempt_id) else {
                return Err(session_error("model response has no prepared attempt"));
            };
            let Some(output) = outputs.get(&response.output_id) else {
                return Err(session_error(
                    "model response references unknown model output",
                ));
            };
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
                output_id: response.output_id.clone(),
                output: output.clone(),
                message: id.clone(),
                projection: response.projection.clone(),
            };
            let artifacts = ModelResponseArtifacts {
                attempt_id: response.attempt_id.clone(),
                output_id: response.output_id.clone(),
                output: output.clone(),
                message: id.clone(),
                projection: response.projection.clone(),
            };
            (
                JournalEventManifest::ModelResponded(manifest),
                vec![output.clone(), id],
                JournalEventArtifacts::ModelResponse(artifacts),
            )
        }
        SessionEvent::ActionExecuted(execution) => {
            let (id, artifacts) = put_action_execution(transaction, execution)?;
            (
                JournalEventManifest::ActionExecuted(id.clone()),
                vec![id],
                JournalEventArtifacts::ActionExecution(artifacts),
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
                JournalEventArtifacts::Plain,
            )
        }
        SessionEvent::ContextTransformed(transform) => {
            let id = put_context_transform(transaction, transform)?;
            (
                JournalEventManifest::ContextTransformed(id.clone()),
                vec![id],
                JournalEventArtifacts::Plain,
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
            let artifacts = match appended {
                ConversationMessage::User(_message) => JournalEventArtifacts::Plain,
                ConversationMessage::Assistant(_message) => JournalEventArtifacts::Plain,
                ConversationMessage::ToolResult(result) => JournalEventArtifacts::ToolResult {
                    message: id.clone(),
                    tool_call_id: result.tool_call_id().to_owned(),
                },
            };
            (
                JournalEventManifest::MessageAppended(id.clone()),
                vec![id],
                artifacts,
            )
        }
        SessionEvent::KnowledgeObserved(observation) => {
            let id = put_typed(
                transaction,
                "ansi.observation",
                OBSERVATION_SCHEMA,
                observation,
                Vec::new(),
            )?;
            (
                JournalEventManifest::KnowledgeObserved(id.clone()),
                vec![id],
                JournalEventArtifacts::Plain,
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
                JournalEventArtifacts::Plain,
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
                JournalEventArtifacts::Plain,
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
                JournalEventArtifacts::Plain,
            )
        }
        SessionEvent::SkillResourceRead(resource) => {
            let id = put_typed(
                transaction,
                "ansi.skill_resource_read",
                SKILL_RESOURCE_READ_SCHEMA,
                resource,
                Vec::new(),
            )?;
            (
                JournalEventManifest::SkillResourceRead(id.clone()),
                vec![id],
                JournalEventArtifacts::Plain,
            )
        }
        SessionEvent::TurnStarted(turn) => (
            JournalEventManifest::TurnStarted(*turn),
            Vec::new(),
            JournalEventArtifacts::Plain,
        ),
        SessionEvent::StateChanged(state) => (
            JournalEventManifest::StateChanged(*state),
            Vec::new(),
            JournalEventArtifacts::Plain,
        ),
    };
    let id = put_typed(
        transaction,
        JOURNAL_EVENT_KIND,
        JOURNAL_EVENT_SCHEMA,
        &manifest,
        links,
    )?;
    Ok((id, artifacts))
}

pub(super) fn get_journal_events(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<Vec<SessionEvent>, SessionError> {
    let mut events = Vec::new();
    for id in ids {
        let (manifest, links) = get_typed_with_links::<JournalEventManifest>(
            store,
            id,
            JOURNAL_EVENT_KIND,
            JOURNAL_EVENT_SCHEMA,
        )?;
        let expected_links = journal_event_links(&manifest);
        verify_object_links(id, &links, &expected_links)?;
        let event = match manifest {
            JournalEventManifest::ModelAttemptPrepared(attempt) => {
                SessionEvent::ModelAttemptPrepared(get_model_attempt(store, &attempt)?)
            }
            JournalEventManifest::ModelOutputReceived(output) => {
                SessionEvent::ModelOutputReceived(get_model_output(store, &output)?)
            }
            JournalEventManifest::ModelAttemptFailed(failure_id) => {
                let (failure, links) = get_typed_with_links::<ModelFailure>(
                    store,
                    &failure_id,
                    "ansi.model_failure",
                    MODEL_FAILURE_SCHEMA,
                )?;
                let compact = PersistedFailureManifest {
                    attempt_id: failure.attempt_id.clone(),
                    output_id: failure.output_id.clone(),
                };
                verify_failure_links(store, &failure_id, &compact, &links)?;
                SessionEvent::ModelAttemptFailed(failure)
            }
            JournalEventManifest::ModelResponded(response) => {
                let output = get_model_output(store, &response.output)?;
                if output.id() != &response.output_id || output.attempt_id != response.attempt_id {
                    return Err(session_error(
                        "model response does not match its provider output",
                    ));
                }
                let message = get_unlinked_typed::<ConversationMessage>(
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
                    output_id: response.output_id,
                    message,
                    projection: response.projection,
                })
            }
            JournalEventManifest::ActionExecuted(execution) => {
                SessionEvent::ActionExecuted(get_action_execution(store, &execution)?)
            }
            JournalEventManifest::EffectRecorded(event) => SessionEvent::EffectRecorded(
                get_unlinked_typed(store, &event, "ansi.effect_event", "ansi.effect_event.v1")?,
            ),
            JournalEventManifest::ContextTransformed(transform) => {
                SessionEvent::ContextTransformed(get_context_transform(store, &transform)?)
            }
            JournalEventManifest::MessageAppended(message) => {
                let value = get_unlinked_typed(
                    store,
                    &message,
                    "ansi.conversation_message",
                    "ansi.conversation_message.v1",
                )?;
                SessionEvent::MessageAppended(value)
            }
            JournalEventManifest::KnowledgeObserved(observation) => {
                SessionEvent::KnowledgeObserved(get_unlinked_typed(
                    store,
                    &observation,
                    "ansi.observation",
                    OBSERVATION_SCHEMA,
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
                SessionEvent::SkillCatalogObserved(get_unlinked_typed(
                    store,
                    &catalog,
                    "ansi.skill_catalog",
                    "ansi.skill_catalog.v1",
                )?)
            }
            JournalEventManifest::SkillActivated(activation) => {
                SessionEvent::SkillActivated(get_unlinked_typed(
                    store,
                    &activation,
                    "ansi.skill_activation",
                    "ansi.skill_activation.v1",
                )?)
            }
            JournalEventManifest::SkillResourceRead(resource) => {
                SessionEvent::SkillResourceRead(get_unlinked_typed(
                    store,
                    &resource,
                    "ansi.skill_resource_read",
                    SKILL_RESOURCE_READ_SCHEMA,
                )?)
            }
            JournalEventManifest::TurnStarted(turn) => SessionEvent::TurnStarted(turn),
            JournalEventManifest::StateChanged(state) => SessionEvent::StateChanged(state),
        };
        events.push(event);
    }
    Ok(events)
}

pub(super) fn get_persisted_projection_facts(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<Vec<PersistedProjectionFact>, SessionError> {
    let mut facts = Vec::new();
    for id in ids {
        let (manifest, links) = get_typed_with_links::<JournalEventManifest>(
            store,
            id,
            JOURNAL_EVENT_KIND,
            JOURNAL_EVENT_SCHEMA,
        )?;
        let expected_links = journal_event_links(&manifest);
        verify_object_links(id, &links, &expected_links)?;
        let fact = match manifest {
            JournalEventManifest::ModelAttemptPrepared(attempt) => {
                let attempt = get_persisted_attempt(store, &attempt)?;
                PersistedProjectionFact::AttemptPrepared {
                    id: attempt.id,
                    turn: attempt.turn,
                    number: attempt.number,
                }
            }
            JournalEventManifest::ModelOutputReceived(output) => {
                let output = get_persisted_output(store, &output)?;
                PersistedProjectionFact::OutputReceived {
                    id: output.id,
                    attempt_id: output.attempt_id,
                }
            }
            JournalEventManifest::ModelAttemptFailed(failure_id) => {
                let (failure, links) = get_typed_with_links::<PersistedFailureManifest>(
                    store,
                    &failure_id,
                    "ansi.model_failure",
                    MODEL_FAILURE_SCHEMA,
                )?;
                verify_failure_links(store, &failure_id, &failure, &links)?;
                PersistedProjectionFact::AttemptFailed {
                    attempt_id: failure.attempt_id,
                    output_id: failure.output_id,
                }
            }
            JournalEventManifest::ModelResponded(response) => {
                let output = get_persisted_output(store, &response.output)?;
                if output.id != response.output_id || output.attempt_id != response.attempt_id {
                    return Err(session_error(
                        "model response does not match its provider output",
                    ));
                }
                let (message, links) = get_typed_with_links::<ConversationMessage>(
                    store,
                    &response.message,
                    "ansi.conversation_message",
                    "ansi.conversation_message.v1",
                )?;
                verify_object_links(&response.message, &links, &[])?;
                let ConversationMessage::Assistant(message) = message else {
                    return Err(session_error(
                        "model response object is not an assistant message",
                    ));
                };
                PersistedProjectionFact::Responded {
                    attempt_id: response.attempt_id,
                    output_id: response.output_id,
                    message,
                }
            }
            JournalEventManifest::ActionExecuted(execution_id) => {
                let (execution, links) = get_typed_with_links::<ActionExecutionManifest>(
                    store,
                    &execution_id,
                    "ansi.action_execution",
                    ACTION_EXECUTION_SCHEMA,
                )?;
                let mut expected_links = vec![execution.action.clone()];
                expected_links.extend(execution.observations.iter().cloned());
                verify_object_links(&execution_id, &links, &expected_links)?;
                let (action, action_links) = get_typed_with_links::<PersistedActionManifest>(
                    store,
                    &execution.action,
                    "ansi.action",
                    "ansi.action.v1",
                )?;
                verify_object_links(&execution.action, &action_links, &[])?;
                let trim = match action {
                    PersistedActionManifest::Read => StructuralTrimAction::Read,
                    PersistedActionManifest::Search => StructuralTrimAction::Search,
                    PersistedActionManifest::Other => StructuralTrimAction::Other,
                };
                PersistedProjectionFact::ActionExecuted {
                    attempt_id: execution.attempt_id,
                    tool_call_id: execution.tool_call_id,
                    trim,
                }
            }
            JournalEventManifest::EffectRecorded(effect_id) => {
                let (effect, links) = get_typed_with_links::<PersistedEffectManifest>(
                    store,
                    &effect_id,
                    "ansi.effect_event",
                    "ansi.effect_event.v1",
                )?;
                verify_object_links(&effect_id, &links, &[])?;
                let (effect, phase) = match effect {
                    PersistedEffectManifest::Planned(effect) => {
                        (effect, PersistedEffectPhase::Planned)
                    }
                    PersistedEffectManifest::Started(effect) => {
                        (effect, PersistedEffectPhase::Started)
                    }
                    PersistedEffectManifest::Completed(effect)
                    | PersistedEffectManifest::Failed(effect)
                    | PersistedEffectManifest::Ambiguous(effect) => {
                        (effect, PersistedEffectPhase::Terminal)
                    }
                };
                PersistedProjectionFact::Effect {
                    id: effect.id,
                    phase,
                }
            }
            JournalEventManifest::ContextTransformed(transform_id) => {
                let (transform, links) = get_typed_with_links::<ContextTransformManifest>(
                    store,
                    &transform_id,
                    "ansi.context_transform",
                    CONTEXT_TRANSFORM_SCHEMA,
                )?;
                verify_object_links(
                    &transform_id,
                    &links,
                    &[transform.source.clone(), transform.replacement.clone()],
                )?;
                let (source, source_links) = get_typed_with_links::<ConversationPrefixManifest>(
                    store,
                    &transform.source,
                    "ansi.conversation_prefix",
                    CONVERSATION_PREFIX_SCHEMA,
                )?;
                verify_object_links(&transform.source, &source_links, &source.messages)?;
                PersistedProjectionFact::ContextTransformed {
                    source: source.cursor,
                    replacement: get_conversation_prefix(store, &transform.replacement)?,
                }
            }
            JournalEventManifest::MessageAppended(message_id) => {
                let (message, links) = get_typed_with_links(
                    store,
                    &message_id,
                    "ansi.conversation_message",
                    "ansi.conversation_message.v1",
                )?;
                verify_object_links(&message_id, &links, &[])?;
                PersistedProjectionFact::MessageAppended(message)
            }
            JournalEventManifest::KnowledgeObserved(observation_id) => {
                let (observation, links) = get_typed_with_links(
                    store,
                    &observation_id,
                    "ansi.observation",
                    OBSERVATION_SCHEMA,
                )?;
                verify_object_links(&observation_id, &links, &[])?;
                PersistedProjectionFact::KnowledgeObserved(observation)
            }
            JournalEventManifest::UserActionRecorded(_action) => {
                PersistedProjectionFact::UserActionRecorded
            }
            JournalEventManifest::TurnStarted(turn) => PersistedProjectionFact::TurnStarted(turn),
            JournalEventManifest::StateChanged(state) => {
                PersistedProjectionFact::StateChanged(state)
            }
            JournalEventManifest::SkillCatalogObserved(_catalog) => {
                PersistedProjectionFact::SkillCatalogObserved
            }
            JournalEventManifest::SkillActivated(activation_id) => {
                let (activation, links) = get_typed_with_links(
                    store,
                    &activation_id,
                    "ansi.skill_activation",
                    "ansi.skill_activation.v1",
                )?;
                verify_object_links(&activation_id, &links, &[])?;
                PersistedProjectionFact::SkillActivated(activation)
            }
            JournalEventManifest::SkillResourceRead(resource_id) => {
                let (resource, links) = get_typed_with_links(
                    store,
                    &resource_id,
                    "ansi.skill_resource_read",
                    SKILL_RESOURCE_READ_SCHEMA,
                )?;
                verify_object_links(&resource_id, &links, &[])?;
                PersistedProjectionFact::SkillResourceRead(resource)
            }
        };
        facts.push(fact);
    }
    Ok(facts)
}

fn get_persisted_attempt(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<PersistedAttemptManifest, SessionError> {
    let (attempt, links) = get_typed_with_links::<PersistedAttemptManifest>(
        store,
        id,
        "ansi.model_attempt",
        MODEL_ATTEMPT_SCHEMA,
    )?;
    verify_object_links(
        id,
        &links,
        &[attempt.request.clone(), attempt.action_domain.clone()],
    )?;
    Ok(attempt)
}

fn get_persisted_output(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<PersistedOutputManifest, SessionError> {
    let (output, links) = get_typed_with_links::<PersistedOutputManifest>(
        store,
        id,
        "ansi.model_output",
        MODEL_OUTPUT_SCHEMA,
    )?;
    let Some(attempt) = links.first() else {
        return Err(session_error("model output has no prepared attempt link"));
    };
    let attempt_manifest = get_persisted_attempt(store, attempt)?;
    if attempt_manifest.id != output.attempt_id {
        return Err(session_error(
            "model output does not match its prepared attempt",
        ));
    }
    let mut expected_links = vec![attempt.clone(), output.message.clone()];
    if let Some(provider_response) = &output.provider_response {
        expected_links.push(provider_response.clone());
    }
    verify_object_links(id, &links, &expected_links)?;
    Ok(output)
}

fn verify_failure_links(
    store: &ContentStore,
    id: &ObjectId,
    failure: &PersistedFailureManifest,
    links: &[ObjectId],
) -> Result<(), SessionError> {
    let Some(attempt) = links.first() else {
        return Err(session_error("model failure has no prepared attempt link"));
    };
    let attempt_manifest = get_persisted_attempt(store, attempt)?;
    if attempt_manifest.id != failure.attempt_id {
        return Err(session_error(
            "model failure does not match its prepared attempt",
        ));
    }
    let mut expected_links = vec![attempt.clone()];
    if let Some(output_id) = &failure.output_id {
        let Some(output) = links.get(1) else {
            return Err(session_error("model failure has no provider output link"));
        };
        let output_manifest = get_persisted_output(store, output)?;
        if &output_manifest.id != output_id || output_manifest.attempt_id != failure.attempt_id {
            return Err(session_error(
                "model failure does not match its provider output",
            ));
        }
        expected_links.push(output.clone());
    }
    verify_object_links(id, links, &expected_links)
}

fn journal_event_links(manifest: &JournalEventManifest) -> Vec<ObjectId> {
    match manifest {
        JournalEventManifest::ModelResponded(response) => {
            vec![response.output.clone(), response.message.clone()]
        }
        JournalEventManifest::ModelAttemptPrepared(id)
        | JournalEventManifest::ModelOutputReceived(id)
        | JournalEventManifest::ModelAttemptFailed(id)
        | JournalEventManifest::ActionExecuted(id)
        | JournalEventManifest::EffectRecorded(id)
        | JournalEventManifest::ContextTransformed(id)
        | JournalEventManifest::MessageAppended(id)
        | JournalEventManifest::KnowledgeObserved(id)
        | JournalEventManifest::UserActionRecorded(id)
        | JournalEventManifest::SkillCatalogObserved(id)
        | JournalEventManifest::SkillActivated(id)
        | JournalEventManifest::SkillResourceRead(id) => vec![id.clone()],
        JournalEventManifest::TurnStarted(_) | JournalEventManifest::StateChanged(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::action::{Action, Bash, Search, SearchOutput};

    #[test]
    fn persisted_action_manifest_ignores_adjacent_action_payloads() {
        let actions = [
            (
                Action::Search(Search {
                    pattern: "needle".to_owned(),
                    path: None,
                    glob: None,
                    output: SearchOutput::Content,
                    before: 0,
                    after: 0,
                    case_insensitive: false,
                    file_type: None,
                    head_limit: Some(1),
                    offset: 0,
                    multiline: false,
                }),
                StructuralTrimAction::Search,
            ),
            (
                Action::Bash(Bash {
                    command: "printf ignored".to_owned(),
                    timeout_millis: None,
                }),
                StructuralTrimAction::Other,
            ),
        ];
        for (action, expected) in actions {
            let object =
                StoredObject::new_cbor("ansi.action", "ansi.action.v1", &action, Vec::new())
                    .unwrap();
            let decoded = object.decode_cbor::<PersistedActionManifest>().unwrap();
            let actual = match decoded {
                PersistedActionManifest::Read => StructuralTrimAction::Read,
                PersistedActionManifest::Search => StructuralTrimAction::Search,
                PersistedActionManifest::Other => StructuralTrimAction::Other,
            };
            assert_eq!(actual, expected);
        }
    }
}
