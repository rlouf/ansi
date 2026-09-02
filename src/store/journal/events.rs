//! Encodes and decodes the runtime journal events recorded inside one
//! transcript event, and the compact projection facts replayed from them.

use std::collections::BTreeMap;

use crate::provider::conversation::ConversationMessage;
use crate::provider::model::{ModelOutput, ProviderResponseArtifact};
use crate::runtime::context::StructuralTrimAction;
use crate::runtime::journal::{EffectTransition, ProjectionFact, SessionEvent};
use crate::runtime::trajectory::{
    ModelAttemptId, ModelFailure, ModelOutputId, ModelOutputRecord, ModelResponse,
    ResponseProjection,
};
use crate::store::content::{ContentStore, ObjectId, StoreTransaction};
use crate::transcript::SessionError;

use super::codec::{get_typed_with_links, get_unlinked_typed, put_typed, verify_object_links};
use super::provenance::{
    get_action_execution, get_context_transform, get_conversation_prefix, get_model_attempt,
    get_user_action, put_action_execution, put_action_execution_provenance, put_context_transform,
    put_model_attempt, put_model_failure_provenance, put_model_output_provenance,
    put_model_response_provenance, put_tool_result_provenance, put_user_action,
};
use super::schema::{
    ACTION, ACTION_EXECUTION, ActionExecutionManifest, CONTEXT_TRANSFORM, CONVERSATION_MESSAGE,
    CONVERSATION_PREFIX, ContextTransformManifest, ConversationPrefixManifest, EFFECT_EVENT,
    JOURNAL_EVENT, JournalEventManifest, MODEL_ATTEMPT, MODEL_FAILURE, MODEL_OUTPUT,
    ModelOutputManifest, ModelResponseManifest, OBSERVATION, ObjectType, PROVIDER_RESPONSE,
    PersistedActionManifest, PersistedAttemptManifest, PersistedEffectManifest,
    PersistedFailureManifest, PersistedOutputManifest, SKILL_ACTIVATION, SKILL_CATALOG,
    SKILL_RESOURCE_READ,
};

pub(super) struct ModelResponseArtifacts {
    pub(super) attempt_id: ModelAttemptId,
    pub(super) output_id: ModelOutputId,
    pub(super) output: ObjectId,
    pub(super) message: ObjectId,
    pub(super) projection: ResponseProjection,
}

pub(super) struct ModelOutputArtifacts {
    pub(super) id: ModelOutputId,
    pub(super) attempt_id: ModelAttemptId,
    pub(super) object: ObjectId,
}

pub(super) struct ExecutionArtifacts {
    pub(super) attempt_id: ModelAttemptId,
    pub(super) tool_call_id: String,
    pub(super) action: ObjectId,
    pub(super) observations: Vec<ObjectId>,
}

#[derive(Clone)]
pub(super) struct ToolCallArtifacts {
    pub(super) id: ObjectId,
    pub(super) position: usize,
}

/// What an encoded journal event contributes to later events' links and
/// derivations.
pub(super) enum JournalEventArtifacts {
    Plain,
    ModelAttempt {
        attempt_id: ModelAttemptId,
        object: ObjectId,
    },
    ModelOutput(ModelOutputArtifacts),
    ModelFailure {
        attempt_id: ModelAttemptId,
        output_id: Option<ModelOutputId>,
        object: ObjectId,
    },
    ModelResponse(ModelResponseArtifacts),
    ActionExecution(ExecutionArtifacts),
    ToolResult {
        message: ObjectId,
        tool_call_id: String,
    },
}

/// Whether encoding also records producer derivations.
///
/// Checkpoints skip them: only the final append is exact provenance, and a
/// checkpoint may be superseded many times before that.
#[derive(Clone, Copy)]
pub(super) enum Provenance {
    Record,
    Skip,
}

/// Encodes a journal incrementally, remembering the attempt and output
/// objects earlier events introduced so later events can link to them.
///
/// The encoder survives across checkpoints of one write, which is what makes
/// checkpoint encoding suffix-only: a `ModelResponded` in a later suffix
/// still finds the attempt and output objects an earlier checkpoint stored.
#[derive(Clone)]
pub(super) struct JournalEncoder {
    journal: Vec<ObjectId>,
    attempts: BTreeMap<ModelAttemptId, ObjectId>,
    outputs: BTreeMap<ModelOutputId, ObjectId>,
    tool_calls: BTreeMap<String, ToolCallArtifacts>,
}

impl JournalEncoder {
    pub(super) fn new() -> Self {
        Self {
            journal: Vec::new(),
            attempts: BTreeMap::new(),
            outputs: BTreeMap::new(),
            tool_calls: BTreeMap::new(),
        }
    }

    /// Rebuilds the encoder from a stored journal so a recovered write can
    /// keep checkpointing after the prefix it inherited.
    pub(super) fn resume(
        store: &ContentStore,
        journal: Vec<ObjectId>,
    ) -> Result<Self, SessionError> {
        let mut encoder = Self::new();
        for id in &journal {
            let (manifest, links) =
                get_typed_with_links::<JournalEventManifest>(store, id, JOURNAL_EVENT)?;
            verify_object_links(id, &links, &manifest.links())?;
            match manifest {
                JournalEventManifest::ModelAttemptPrepared(attempt) => {
                    let manifest = get_persisted_attempt(store, &attempt)?;
                    encoder.attempts.insert(manifest.id, attempt);
                }
                JournalEventManifest::ModelOutputReceived(output) => {
                    let manifest = get_persisted_output(store, &output)?;
                    encoder.outputs.insert(manifest.id, output);
                }
                JournalEventManifest::ModelAttemptFailed(_)
                | JournalEventManifest::ModelResponded(_)
                | JournalEventManifest::ActionExecuted(_)
                | JournalEventManifest::EffectRecorded(_)
                | JournalEventManifest::ContextTransformed(_)
                | JournalEventManifest::MessageAppended(_)
                | JournalEventManifest::KnowledgeObserved(_)
                | JournalEventManifest::UserActionRecorded(_)
                | JournalEventManifest::StepStarted(_)
                | JournalEventManifest::SkillCatalogObserved(_)
                | JournalEventManifest::SkillActivated(_)
                | JournalEventManifest::SkillResourceRead(_)
                | JournalEventManifest::StateChanged(_) => {}
            }
        }
        encoder.journal = journal;
        Ok(encoder)
    }

    pub(super) fn journal(&self) -> &[ObjectId] {
        &self.journal
    }

    pub(super) fn put_event(
        &mut self,
        transaction: &StoreTransaction<'_>,
        event: &SessionEvent,
        provenance: Provenance,
    ) -> Result<(), SessionError> {
        let (id, artifacts) = put_journal_event(transaction, event, &self.attempts, &self.outputs)?;
        self.record(transaction, artifacts, provenance)?;
        self.journal.push(id);
        Ok(())
    }

    fn record(
        &mut self,
        transaction: &StoreTransaction<'_>,
        artifacts: JournalEventArtifacts,
        provenance: Provenance,
    ) -> Result<(), SessionError> {
        match artifacts {
            JournalEventArtifacts::Plain => Ok(()),
            JournalEventArtifacts::ModelAttempt { attempt_id, object } => {
                self.attempts.insert(attempt_id, object);
                Ok(())
            }
            JournalEventArtifacts::ModelOutput(output) => {
                self.outputs
                    .insert(output.id.clone(), output.object.clone());
                let attempt = self.attempt(&output.attempt_id, "model output")?;
                match provenance {
                    Provenance::Record => {
                        put_model_output_provenance(transaction, &output, attempt)
                    }
                    Provenance::Skip => Ok(()),
                }
            }
            JournalEventArtifacts::ModelFailure {
                attempt_id,
                output_id,
                object,
            } => {
                let attempt = self.attempt(&attempt_id, "model failure")?;
                let output = match &output_id {
                    Some(output_id) => self.outputs.get(output_id),
                    None => None,
                };
                match provenance {
                    Provenance::Record => {
                        put_model_failure_provenance(transaction, &object, attempt, output)
                    }
                    Provenance::Skip => Ok(()),
                }
            }
            JournalEventArtifacts::ModelResponse(response) => {
                let attempt = self.attempt(&response.attempt_id, "model response")?;
                match provenance {
                    Provenance::Record => {
                        let calls = put_model_response_provenance(transaction, &response, attempt)?;
                        self.remember_tool_calls(calls)
                    }
                    Provenance::Skip => Ok(()),
                }
            }
            JournalEventArtifacts::ActionExecution(execution) => {
                let attempt = self.attempt(&execution.attempt_id, "action execution")?;
                match provenance {
                    Provenance::Record => {
                        let call = self.tool_call(&execution.tool_call_id, "action execution")?;
                        put_action_execution_provenance(transaction, &execution, attempt, call)
                    }
                    Provenance::Skip => Ok(()),
                }
            }
            JournalEventArtifacts::ToolResult {
                message,
                tool_call_id,
            } => match provenance {
                Provenance::Record => {
                    let call = self.tool_call(&tool_call_id, "tool result")?;
                    put_tool_result_provenance(transaction, &message, call)
                }
                Provenance::Skip => Ok(()),
            },
        }
    }

    fn attempt(&self, id: &ModelAttemptId, what: &str) -> Result<&ObjectId, SessionError> {
        let Some(attempt) = self.attempts.get(id) else {
            return Err(SessionError::corrupt(format!(
                "{what} has no prepared model attempt"
            )));
        };
        Ok(attempt)
    }

    fn tool_call(&self, id: &str, what: &str) -> Result<&ToolCallArtifacts, SessionError> {
        let Some(call) = self.tool_calls.get(id) else {
            return Err(SessionError::corrupt(format!(
                "{what} references unknown tool call {id}"
            )));
        };
        Ok(call)
    }

    fn remember_tool_calls(
        &mut self,
        calls: BTreeMap<String, ToolCallArtifacts>,
    ) -> Result<(), SessionError> {
        for (call_id, call) in calls {
            if self.tool_calls.insert(call_id.clone(), call).is_some() {
                return Err(SessionError::corrupt(format!(
                    "model response repeats tool call {call_id}"
                )));
            }
        }
        Ok(())
    }
}

type EncodedEvent = (JournalEventManifest, Vec<ObjectId>, JournalEventArtifacts);

fn put_journal_event(
    transaction: &StoreTransaction<'_>,
    event: &SessionEvent,
    attempts: &BTreeMap<ModelAttemptId, ObjectId>,
    outputs: &BTreeMap<ModelOutputId, ObjectId>,
) -> Result<(ObjectId, JournalEventArtifacts), SessionError> {
    let (manifest, links, artifacts) = match event {
        SessionEvent::ModelAttemptPrepared(attempt) => {
            let id = put_model_attempt(transaction, attempt)?;
            let artifacts = JournalEventArtifacts::ModelAttempt {
                attempt_id: attempt.id().clone(),
                object: id.clone(),
            };
            linked(id, JournalEventManifest::ModelAttemptPrepared, artifacts)
        }
        SessionEvent::ModelOutputReceived(output) => {
            put_received_output(transaction, output, attempts)?
        }
        SessionEvent::ModelAttemptFailed(failure) => {
            put_failed_attempt(transaction, failure, attempts, outputs)?
        }
        SessionEvent::ModelResponded(response) => {
            put_model_response(transaction, response, attempts, outputs)?
        }
        SessionEvent::ActionExecuted(execution) => {
            let (id, artifacts) = put_action_execution(transaction, execution)?;
            let artifacts = JournalEventArtifacts::ActionExecution(artifacts);
            linked(id, JournalEventManifest::ActionExecuted, artifacts)
        }
        SessionEvent::EffectRecorded(event) => put_plain(
            transaction,
            EFFECT_EVENT,
            event,
            JournalEventManifest::EffectRecorded,
        )?,
        SessionEvent::ContextTransformed(transform) => {
            let id = put_context_transform(transaction, transform)?;
            linked(
                id,
                JournalEventManifest::ContextTransformed,
                JournalEventArtifacts::Plain,
            )
        }
        SessionEvent::MessageAppended(appended) => put_appended_message(transaction, appended)?,
        SessionEvent::KnowledgeObserved(observation) => put_plain(
            transaction,
            OBSERVATION,
            observation,
            JournalEventManifest::KnowledgeObserved,
        )?,
        SessionEvent::UserActionRecorded(action) => {
            let id = put_user_action(transaction, action)?;
            linked(
                id,
                JournalEventManifest::UserActionRecorded,
                JournalEventArtifacts::Plain,
            )
        }
        SessionEvent::SkillCatalogObserved(catalog) => put_plain(
            transaction,
            SKILL_CATALOG,
            catalog,
            JournalEventManifest::SkillCatalogObserved,
        )?,
        SessionEvent::SkillActivated(activation) => put_plain(
            transaction,
            SKILL_ACTIVATION,
            activation,
            JournalEventManifest::SkillActivated,
        )?,
        SessionEvent::SkillResourceRead(resource) => put_plain(
            transaction,
            SKILL_RESOURCE_READ,
            resource,
            JournalEventManifest::SkillResourceRead,
        )?,
        SessionEvent::StepStarted(turn) => unlinked(JournalEventManifest::StepStarted(*turn)),
        SessionEvent::StateChanged(state) => unlinked(JournalEventManifest::StateChanged(*state)),
    };
    let id = put_typed(transaction, JOURNAL_EVENT, &manifest, links)?;
    Ok((id, artifacts))
}

fn linked(
    id: ObjectId,
    wrap: fn(ObjectId) -> JournalEventManifest,
    artifacts: JournalEventArtifacts,
) -> EncodedEvent {
    (wrap(id.clone()), vec![id], artifacts)
}

fn unlinked(manifest: JournalEventManifest) -> EncodedEvent {
    (manifest, Vec::new(), JournalEventArtifacts::Plain)
}

fn put_plain<T: serde::Serialize>(
    transaction: &StoreTransaction<'_>,
    object_type: ObjectType,
    value: &T,
    wrap: fn(ObjectId) -> JournalEventManifest,
) -> Result<EncodedEvent, SessionError> {
    let id = put_typed(transaction, object_type, value, Vec::new())?;
    Ok(linked(id, wrap, JournalEventArtifacts::Plain))
}

fn put_appended_message(
    transaction: &StoreTransaction<'_>,
    appended: &ConversationMessage,
) -> Result<EncodedEvent, SessionError> {
    let id = put_typed(transaction, CONVERSATION_MESSAGE, appended, Vec::new())?;
    let artifacts = match appended {
        ConversationMessage::User(_) | ConversationMessage::Assistant(_) => {
            JournalEventArtifacts::Plain
        }
        ConversationMessage::ToolResult(result) => JournalEventArtifacts::ToolResult {
            message: id.clone(),
            tool_call_id: result.tool_call_id().to_owned(),
        },
    };
    Ok((
        JournalEventManifest::MessageAppended(id.clone()),
        vec![id],
        artifacts,
    ))
}

fn put_received_output(
    transaction: &StoreTransaction<'_>,
    output: &ModelOutputRecord,
    attempts: &BTreeMap<ModelAttemptId, ObjectId>,
) -> Result<EncodedEvent, SessionError> {
    let Some(attempt) = attempts.get(&output.attempt_id) else {
        return Err(SessionError::corrupt(
            "model output has no prepared attempt",
        ));
    };
    let id = put_model_output(transaction, output, attempt)?;
    let artifacts = ModelOutputArtifacts {
        id: output.id().clone(),
        attempt_id: output.attempt_id.clone(),
        object: id.clone(),
    };
    Ok((
        JournalEventManifest::ModelOutputReceived(id.clone()),
        vec![id],
        JournalEventArtifacts::ModelOutput(artifacts),
    ))
}

fn put_failed_attempt(
    transaction: &StoreTransaction<'_>,
    failure: &ModelFailure,
    attempts: &BTreeMap<ModelAttemptId, ObjectId>,
    outputs: &BTreeMap<ModelOutputId, ObjectId>,
) -> Result<EncodedEvent, SessionError> {
    let Some(attempt) = attempts.get(&failure.attempt_id) else {
        return Err(SessionError::corrupt(
            "model failure has no prepared attempt",
        ));
    };
    let mut links = vec![attempt.clone()];
    if let Some(output_id) = &failure.output_id {
        let Some(output) = outputs.get(output_id) else {
            return Err(SessionError::corrupt(
                "model failure references unknown model output",
            ));
        };
        links.push(output.clone());
    }
    let id = put_typed(transaction, MODEL_FAILURE, failure, links)?;
    let artifacts = JournalEventArtifacts::ModelFailure {
        attempt_id: failure.attempt_id.clone(),
        output_id: failure.output_id.clone(),
        object: id.clone(),
    };
    Ok((
        JournalEventManifest::ModelAttemptFailed(id.clone()),
        vec![id],
        artifacts,
    ))
}

fn put_model_response(
    transaction: &StoreTransaction<'_>,
    response: &ModelResponse,
    attempts: &BTreeMap<ModelAttemptId, ObjectId>,
    outputs: &BTreeMap<ModelOutputId, ObjectId>,
) -> Result<EncodedEvent, SessionError> {
    if !attempts.contains_key(&response.attempt_id) {
        return Err(SessionError::corrupt(
            "model response has no prepared attempt",
        ));
    }
    let Some(output) = outputs.get(&response.output_id) else {
        return Err(SessionError::corrupt(
            "model response references unknown model output",
        ));
    };
    let value = ConversationMessage::Assistant(response.message.clone());
    let message = put_typed(transaction, CONVERSATION_MESSAGE, &value, Vec::new())?;
    let manifest = ModelResponseManifest {
        attempt_id: response.attempt_id.clone(),
        output_id: response.output_id.clone(),
        output: output.clone(),
        message: message.clone(),
        projection: response.projection.clone(),
    };
    let artifacts = ModelResponseArtifacts {
        attempt_id: response.attempt_id.clone(),
        output_id: response.output_id.clone(),
        output: output.clone(),
        message: message.clone(),
        projection: response.projection.clone(),
    };
    Ok((
        JournalEventManifest::ModelResponded(manifest),
        vec![output.clone(), message],
        JournalEventArtifacts::ModelResponse(artifacts),
    ))
}

fn put_model_output(
    transaction: &StoreTransaction<'_>,
    output: &ModelOutputRecord,
    attempt: &ObjectId,
) -> Result<ObjectId, SessionError> {
    let message = put_typed(
        transaction,
        CONVERSATION_MESSAGE,
        &ConversationMessage::Assistant(output.message.clone()),
        Vec::new(),
    )?;
    let provider_response = match &output.provider_response {
        Some(response) => Some(put_typed(
            transaction,
            PROVIDER_RESPONSE,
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
    put_typed(transaction, MODEL_OUTPUT, &manifest, links)
}

fn get_model_output(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ModelOutputRecord, SessionError> {
    let (manifest, links) = get_typed_with_links::<ModelOutputManifest>(store, id, MODEL_OUTPUT)?;
    let attempt = verify_output_attempt(store, &links, &manifest.attempt_id)?;
    let mut expected_links = vec![attempt.clone(), manifest.message.clone()];
    if let Some(provider_response) = &manifest.provider_response {
        expected_links.push(provider_response.clone());
    }
    verify_object_links(id, &links, &expected_links)?;
    let message = get_assistant_message(store, &manifest.message, "model output")?;
    let provider_response = match manifest.provider_response {
        Some(response) => Some(get_unlinked_typed::<ProviderResponseArtifact>(
            store,
            &response,
            PROVIDER_RESPONSE,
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
        return Err(SessionError::corrupt(format!(
            "model output {id} has an invalid output identifier"
        )));
    }
    Ok(output)
}

fn get_assistant_message(
    store: &ContentStore,
    id: &ObjectId,
    what: &str,
) -> Result<crate::provider::conversation::AssistantMessage, SessionError> {
    let message = get_unlinked_typed::<ConversationMessage>(store, id, CONVERSATION_MESSAGE)?;
    let ConversationMessage::Assistant(message) = message else {
        return Err(SessionError::corrupt(format!(
            "{what} object is not an assistant message"
        )));
    };
    Ok(message)
}

pub(super) fn get_journal_events(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<Vec<SessionEvent>, SessionError> {
    let mut events = Vec::new();
    for id in ids {
        let (manifest, links) =
            get_typed_with_links::<JournalEventManifest>(store, id, JOURNAL_EVENT)?;
        verify_object_links(id, &links, &manifest.links())?;
        events.push(get_journal_event(store, manifest)?);
    }
    Ok(events)
}

fn get_journal_event(
    store: &ContentStore,
    manifest: JournalEventManifest,
) -> Result<SessionEvent, SessionError> {
    let event = match manifest {
        JournalEventManifest::ModelAttemptPrepared(attempt) => {
            SessionEvent::ModelAttemptPrepared(get_model_attempt(store, &attempt)?)
        }
        JournalEventManifest::ModelOutputReceived(output) => {
            SessionEvent::ModelOutputReceived(get_model_output(store, &output)?)
        }
        JournalEventManifest::ModelAttemptFailed(failure_id) => {
            let (failure, links) =
                get_typed_with_links::<ModelFailure>(store, &failure_id, MODEL_FAILURE)?;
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
                return Err(SessionError::corrupt(
                    "model response does not match its provider output",
                ));
            }
            SessionEvent::ModelResponded(ModelResponse {
                attempt_id: response.attempt_id,
                output_id: response.output_id,
                message: get_assistant_message(store, &response.message, "model response")?,
                projection: response.projection,
            })
        }
        JournalEventManifest::ActionExecuted(execution) => {
            SessionEvent::ActionExecuted(get_action_execution(store, &execution)?)
        }
        JournalEventManifest::EffectRecorded(event) => {
            SessionEvent::EffectRecorded(get_unlinked_typed(store, &event, EFFECT_EVENT)?)
        }
        JournalEventManifest::ContextTransformed(transform) => {
            SessionEvent::ContextTransformed(get_context_transform(store, &transform)?)
        }
        JournalEventManifest::MessageAppended(message) => SessionEvent::MessageAppended(
            get_unlinked_typed(store, &message, CONVERSATION_MESSAGE)?,
        ),
        JournalEventManifest::KnowledgeObserved(observation) => {
            SessionEvent::KnowledgeObserved(get_unlinked_typed(store, &observation, OBSERVATION)?)
        }
        JournalEventManifest::UserActionRecorded(action) => {
            SessionEvent::UserActionRecorded(get_user_action(store, &action)?)
        }
        JournalEventManifest::SkillCatalogObserved(catalog) => {
            SessionEvent::SkillCatalogObserved(get_unlinked_typed(store, &catalog, SKILL_CATALOG)?)
        }
        JournalEventManifest::SkillActivated(activation) => {
            SessionEvent::SkillActivated(get_unlinked_typed(store, &activation, SKILL_ACTIVATION)?)
        }
        JournalEventManifest::SkillResourceRead(resource) => SessionEvent::SkillResourceRead(
            get_unlinked_typed(store, &resource, SKILL_RESOURCE_READ)?,
        ),
        JournalEventManifest::StepStarted(turn) => SessionEvent::StepStarted(turn),
        JournalEventManifest::StateChanged(state) => SessionEvent::StateChanged(state),
    };
    Ok(event)
}

/// Hydrates the compact facts projection replay needs, leaving request and
/// response bodies undecoded.
pub(super) fn get_persisted_projection_facts(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<Vec<ProjectionFact>, SessionError> {
    let mut facts = Vec::new();
    for id in ids {
        let (manifest, links) =
            get_typed_with_links::<JournalEventManifest>(store, id, JOURNAL_EVENT)?;
        verify_object_links(id, &links, &manifest.links())?;
        facts.push(persisted_projection_fact(store, manifest)?);
    }
    Ok(facts)
}

fn persisted_projection_fact(
    store: &ContentStore,
    manifest: JournalEventManifest,
) -> Result<ProjectionFact, SessionError> {
    let fact = match manifest {
        JournalEventManifest::ModelAttemptPrepared(attempt) => {
            let attempt = get_persisted_attempt(store, &attempt)?;
            ProjectionFact::AttemptPrepared {
                id: attempt.id,
                step: attempt.step,
                number: attempt.number,
            }
        }
        JournalEventManifest::ModelOutputReceived(output) => {
            let output = get_persisted_output(store, &output)?;
            ProjectionFact::OutputReceived {
                id: output.id,
                attempt_id: output.attempt_id,
            }
        }
        JournalEventManifest::ModelAttemptFailed(failure_id) => {
            let (failure, links) = get_typed_with_links::<PersistedFailureManifest>(
                store,
                &failure_id,
                MODEL_FAILURE,
            )?;
            verify_failure_links(store, &failure_id, &failure, &links)?;
            ProjectionFact::AttemptFailed {
                attempt_id: failure.attempt_id,
                output_id: failure.output_id,
            }
        }
        JournalEventManifest::ModelResponded(response) => response_fact(store, response)?,
        JournalEventManifest::ActionExecuted(execution_id) => execution_fact(store, &execution_id)?,
        JournalEventManifest::EffectRecorded(effect_id) => effect_fact(store, &effect_id)?,
        JournalEventManifest::ContextTransformed(transform_id) => {
            transform_fact(store, &transform_id)?
        }
        JournalEventManifest::MessageAppended(message_id) => ProjectionFact::MessageAppended(
            get_unlinked_typed(store, &message_id, CONVERSATION_MESSAGE)?,
        ),
        JournalEventManifest::KnowledgeObserved(observation_id) => {
            ProjectionFact::KnowledgeObserved(get_unlinked_typed(
                store,
                &observation_id,
                OBSERVATION,
            )?)
        }
        JournalEventManifest::UserActionRecorded(_action) => ProjectionFact::UserActionRecorded,
        JournalEventManifest::StepStarted(turn) => ProjectionFact::StepStarted(turn),
        JournalEventManifest::StateChanged(state) => ProjectionFact::StateChanged(state),
        JournalEventManifest::SkillCatalogObserved(_catalog) => {
            ProjectionFact::SkillCatalogObserved
        }
        JournalEventManifest::SkillActivated(activation_id) => ProjectionFact::SkillActivated(
            get_unlinked_typed(store, &activation_id, SKILL_ACTIVATION)?,
        ),
        JournalEventManifest::SkillResourceRead(resource_id) => ProjectionFact::SkillResourceRead(
            get_unlinked_typed(store, &resource_id, SKILL_RESOURCE_READ)?,
        ),
    };
    Ok(fact)
}

fn response_fact(
    store: &ContentStore,
    response: ModelResponseManifest,
) -> Result<ProjectionFact, SessionError> {
    let output = get_persisted_output(store, &response.output)?;
    if output.id != response.output_id || output.attempt_id != response.attempt_id {
        return Err(SessionError::corrupt(
            "model response does not match its provider output",
        ));
    }
    Ok(ProjectionFact::Responded {
        attempt_id: response.attempt_id,
        output_id: response.output_id,
        message: get_assistant_message(store, &response.message, "model response")?,
    })
}

fn execution_fact(store: &ContentStore, id: &ObjectId) -> Result<ProjectionFact, SessionError> {
    let (execution, links) =
        get_typed_with_links::<ActionExecutionManifest>(store, id, ACTION_EXECUTION)?;
    verify_object_links(id, &links, &execution.links())?;
    let action = get_unlinked_typed::<PersistedActionManifest>(store, &execution.action, ACTION)?;
    let trim = match action {
        PersistedActionManifest::Read => StructuralTrimAction::Read,
        PersistedActionManifest::Search => StructuralTrimAction::Search,
        PersistedActionManifest::Other => StructuralTrimAction::Other,
    };
    Ok(ProjectionFact::ActionExecuted {
        attempt_id: execution.attempt_id,
        tool_call_id: execution.tool_call_id,
        trim,
    })
}

fn effect_fact(store: &ContentStore, id: &ObjectId) -> Result<ProjectionFact, SessionError> {
    let effect = get_unlinked_typed::<PersistedEffectManifest>(store, id, EFFECT_EVENT)?;
    let (effect, transition) = match effect {
        PersistedEffectManifest::Planned(effect) => (effect, EffectTransition::Planned),
        PersistedEffectManifest::Started(effect) => (effect, EffectTransition::Started),
        PersistedEffectManifest::Completed(effect)
        | PersistedEffectManifest::Failed(effect)
        | PersistedEffectManifest::Ambiguous(effect) => (effect, EffectTransition::Terminal),
    };
    Ok(ProjectionFact::Effect {
        id: effect.id,
        transition,
    })
}

fn transform_fact(store: &ContentStore, id: &ObjectId) -> Result<ProjectionFact, SessionError> {
    let (transform, links) =
        get_typed_with_links::<ContextTransformManifest>(store, id, CONTEXT_TRANSFORM)?;
    verify_object_links(
        id,
        &links,
        &[transform.source.clone(), transform.replacement.clone()],
    )?;
    let (source, source_links) = get_typed_with_links::<ConversationPrefixManifest>(
        store,
        &transform.source,
        CONVERSATION_PREFIX,
    )?;
    verify_object_links(&transform.source, &source_links, &source.messages)?;
    Ok(ProjectionFact::ContextTransformed {
        source: source.cursor,
        replacement: get_conversation_prefix(store, &transform.replacement)?,
    })
}

fn get_persisted_attempt(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<PersistedAttemptManifest, SessionError> {
    let (attempt, links) =
        get_typed_with_links::<PersistedAttemptManifest>(store, id, MODEL_ATTEMPT)?;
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
    let (output, links) = get_typed_with_links::<PersistedOutputManifest>(store, id, MODEL_OUTPUT)?;
    let attempt = verify_output_attempt(store, &links, &output.attempt_id)?;
    let mut expected_links = vec![attempt.clone()];
    expected_links.extend(output.links_after_attempt());
    verify_object_links(id, &links, &expected_links)?;
    Ok(output)
}

/// Checks that an output's leading link is the attempt it claims and returns
/// that attempt's object id.
fn verify_output_attempt<'a>(
    store: &ContentStore,
    links: &'a [ObjectId],
    attempt_id: &ModelAttemptId,
) -> Result<&'a ObjectId, SessionError> {
    let Some(attempt) = links.first() else {
        return Err(SessionError::corrupt(
            "model output has no prepared attempt link",
        ));
    };
    let attempt_manifest = get_persisted_attempt(store, attempt)?;
    if attempt_manifest.id != *attempt_id {
        return Err(SessionError::corrupt(
            "model output does not match its prepared attempt",
        ));
    }
    Ok(attempt)
}

fn verify_failure_links(
    store: &ContentStore,
    id: &ObjectId,
    failure: &PersistedFailureManifest,
    links: &[ObjectId],
) -> Result<(), SessionError> {
    let Some(attempt) = links.first() else {
        return Err(SessionError::corrupt(
            "model failure has no prepared attempt link",
        ));
    };
    let attempt_manifest = get_persisted_attempt(store, attempt)?;
    if attempt_manifest.id != failure.attempt_id {
        return Err(SessionError::corrupt(
            "model failure does not match its prepared attempt",
        ));
    }
    let mut expected_links = vec![attempt.clone()];
    if let Some(output_id) = &failure.output_id {
        let Some(output) = links.get(1) else {
            return Err(SessionError::corrupt(
                "model failure has no provider output link",
            ));
        };
        let output_manifest = get_persisted_output(store, output)?;
        if &output_manifest.id != output_id || output_manifest.attempt_id != failure.attempt_id {
            return Err(SessionError::corrupt(
                "model failure does not match its provider output",
            ));
        }
        expected_links.push(output.clone());
    }
    verify_object_links(id, links, &expected_links)
}
