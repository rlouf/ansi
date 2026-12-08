//! Starts, fails, and completes attempts at claimed queue items.
//!
//! An attempt is dispatch's numbered record of one try at a queue item; these
//! methods are the only writers of its lifecycle events.

mod events;
mod index;
mod load;

use ansi_journal::Event;
use rusqlite::{TransactionBehavior, params};

pub(super) use self::events::MAX_WAIT_ARMS;
pub(super) use self::events::attempt_payload;
pub(super) use self::events::{
    AttemptFailureFields, failed_attempt_event, failed_queue_disposition_event,
};
use self::events::{
    AttemptStartFields, claimed_queue_event, completed_attempt_event, completed_queue_event,
    completion_control_event, completion_controls, completion_result, started_attempt_event,
};
pub(super) use self::index::index_attempt;
use self::load::load_running_attempt_for_claim;
pub(super) use self::load::{
    load_attempts, load_attempts_for_queue_item, load_attempts_for_session,
    load_latest_running_attempt,
};
use super::cancellation::live_cancelled_events;
use super::coordination::{claim_is_current_in, release_claim_in_transaction};
use super::journal::{
    append_lifecycle_candidate, append_runtime_event, entry_by_field, same_lifecycle_intention,
    validate_distinct_runtime_identities, validate_event_identity,
};
use super::projection::index_event;
use super::resources::{cancel_resource_in_transaction, resource_kind_for_handle};
use super::routing::load_queue_item;
use super::{Dispatch, DispatchError, database_error};
use crate::dispatch::{
    Attempt, AttemptCompletion, AttemptCompletionDisposition, AttemptControl, AttemptFailure,
    QueueClaim, RuntimeEventIdentity, StartedAttempt,
};
use crate::identity::{QueueItemId, SessionId, attempt_id, run_id_for_attempt};
use crate::state::AttemptStatus;

impl Dispatch {
    /// Returns all durable attempts in input and attempt-number order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be read or
    /// rehydrated as the public typed model.
    pub fn list_attempts(&self) -> Result<Vec<Attempt>, DispatchError> {
        load_attempts(&self.connection)
    }

    /// Returns one queue item's durable attempts in attempt-number order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be read or
    /// rehydrated as the public typed model.
    pub fn list_attempts_for_queue_item(
        &self,
        queue_item_id: &QueueItemId,
    ) -> Result<Vec<Attempt>, DispatchError> {
        load_attempts_for_queue_item(&self.connection, queue_item_id.as_str())
    }

    /// Commits queue-claimed and attempt-started facts under one live claim.
    ///
    /// The final ownership check, both journal appends, both projections, and
    /// the attempt's claim-token association share one immediate transaction.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError::ClaimNotCurrent`] after lease expiry or for a
    /// stale worker/token pair, and another [`DispatchError`] for invalid
    /// identities, lifecycle projection, or storage failure.
    pub fn start_claimed_attempt(
        &mut self,
        claim: &QueueClaim,
        now_ms: i64,
        queue_identity: RuntimeEventIdentity,
        attempt_identity: RuntimeEventIdentity,
        started_at: &str,
        claimed_run_id: Option<&str>,
    ) -> Result<StartedAttempt, DispatchError> {
        if started_at.is_empty() {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "started_at",
            });
        }
        if queue_identity.id() == attempt_identity.id() {
            return Err(DispatchError::DuplicateRuntimeEventIdentity {
                event_id: queue_identity.id().to_owned(),
            });
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| database_error("begin attempt start", error))?;
        if !claim_is_current_in(&transaction, claim, now_ms)? {
            return Err(DispatchError::ClaimNotCurrent {
                queue_item_id: claim.queue_item_id.clone(),
            });
        }
        let Some(queue_item) = load_queue_item(&transaction, claim.queue_item_id.as_str())? else {
            return Err(DispatchError::CorruptProjection {
                table: "queue_items",
                field: "queue_item_id",
            });
        };
        if queue_item.target_agent.is_empty() {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "target_agent",
            });
        }
        let input = entry_by_field(&transaction, "event_id", &queue_item.event_id)?
            .ok_or(DispatchError::CorruptProjection {
                table: "queue_items",
                field: "event_id",
            })?
            .event;
        if let Some(attempt) = load_running_attempt_for_claim(&transaction, claim)? {
            if attempt.started_at != started_at {
                return Err(DispatchError::InvalidCoordinationInput {
                    field: "started_at",
                });
            }
            let Some(run_id) = &attempt.run_id else {
                return Err(DispatchError::CorruptProjection {
                    table: "attempts",
                    field: "run_id",
                });
            };
            if run_id_for_attempt(claimed_run_id, &attempt.id) != *run_id {
                return Err(DispatchError::InvalidCoordinationInput { field: "run_id" });
            }
            let candidates = [
                claimed_queue_event(
                    &queue_identity,
                    &input,
                    &queue_item,
                    attempt.attempt_number,
                    run_id,
                ),
                started_attempt_event(
                    &attempt_identity,
                    &input,
                    &queue_item,
                    &AttemptStartFields {
                        attempt_id: &attempt.id,
                        attempt_number: attempt.attempt_number,
                        run_id,
                        worker_name: &claim.worker_name,
                        started_at,
                    },
                ),
            ];
            let mut events = Vec::new();
            for candidate in candidates {
                let Some(idempotency_key) = &candidate.idempotency_key else {
                    return Err(DispatchError::CorruptProjection {
                        table: "attempts",
                        field: "idempotency_key",
                    });
                };
                let Some(retained) =
                    entry_by_field(&transaction, "idempotency_key", idempotency_key)?
                else {
                    return Err(DispatchError::CorruptProjection {
                        table: "attempts",
                        field: "lifecycle_event",
                    });
                };
                if !same_lifecycle_intention(&candidate, &retained.event) {
                    return Err(DispatchError::RuntimeEventIdentityCollision {
                        event_id: candidate.id,
                    });
                }
                events.push(retained.event);
            }
            transaction
                .commit()
                .map_err(|error| database_error("commit attempt start retry", error))?;
            return Ok(StartedAttempt { attempt, events });
        }
        // An attempt left running by an expired claim is closed, and counted,
        // by `recover_next_abandoned_attempt` before another may start.
        if load_latest_running_attempt(&transaction, &queue_item.id)?.is_some() {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "running_attempt",
            });
        }
        let Some(attempt_number) = queue_item.attempt_count.checked_add(1) else {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "attempt_number",
            });
        };
        let attempt_id = attempt_id(&queue_item.id, attempt_number);
        let run_id = run_id_for_attempt(claimed_run_id, &attempt_id);
        let queue_event = claimed_queue_event(
            &queue_identity,
            &input,
            &queue_item,
            attempt_number,
            &run_id,
        );
        let attempt_event = started_attempt_event(
            &attempt_identity,
            &input,
            &queue_item,
            &AttemptStartFields {
                attempt_id: &attempt_id,
                attempt_number,
                run_id: &run_id,
                worker_name: &claim.worker_name,
                started_at,
            },
        );
        let mut events = Vec::new();
        for event in [queue_event, attempt_event] {
            validate_event_identity(&event)?;
            let candidate = event.clone();
            let outcome = append_lifecycle_candidate(&transaction, event)?;
            if !outcome.inserted && !same_lifecycle_intention(&candidate, &outcome.event) {
                return Err(DispatchError::RuntimeEventIdentityCollision {
                    event_id: candidate.id,
                });
            }
            if outcome.inserted {
                index_event(&transaction, &outcome.event)?;
            }
            events.push(outcome.event);
        }
        transaction
            .execute(
                "UPDATE attempts
                 SET claim_token = ?1, heartbeat_at = ?2
                 WHERE attempt_id = ?3",
                params![claim.token.as_str(), now_ms, attempt_id.as_str()],
            )
            .map_err(|error| database_error("fence running attempt", error))?;
        transaction
            .commit()
            .map_err(|error| database_error("commit attempt start", error))?;
        Ok(StartedAttempt {
            attempt: Attempt {
                id: attempt_id,
                queue_item_id: queue_item.id,
                event_id: queue_item.event_id,
                attempt_number,
                target_agent: queue_item.target_agent,
                worker_name: Some(claim.worker_name.clone()),
                status: AttemptStatus::Running,
                started_at: started_at.to_owned(),
                finished_at: None,
                error: None,
                session_id: queue_item.session_id,
                run_id: Some(run_id),
                project_revision: queue_item.project_revision,
            },
            events,
        })
    }

    /// Records one fenced attempt failure and its retry or dead-letter decision.
    ///
    /// Both lifecycle facts, their projections, claim release, and lock release
    /// share one immediate transaction. Retry availability uses the failed
    /// attempt number for backoff and the next attempt number for idempotency.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError::ClaimNotCurrent`] for stale ownership, or
    /// another [`DispatchError`] for invalid inputs, missing running state,
    /// lifecycle projection, retry-delay overflow, or storage failure.
    pub fn fail_claimed_attempt(
        &mut self,
        claim: &QueueClaim,
        now_ms: i64,
        identities: [RuntimeEventIdentity; 2],
        failure: &AttemptFailure,
    ) -> Result<Vec<Event>, DispatchError> {
        if failure.finished_at.is_empty() {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "finished_at",
            });
        }
        if failure.error.is_empty() {
            return Err(DispatchError::InvalidCoordinationInput { field: "error" });
        }
        if identities[0].id() == identities[1].id() {
            return Err(DispatchError::DuplicateRuntimeEventIdentity {
                event_id: identities[0].id().to_owned(),
            });
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin attempt failure", database))?;
        if !claim_is_current_in(&transaction, claim, now_ms)? {
            return Err(DispatchError::ClaimNotCurrent {
                queue_item_id: claim.queue_item_id.clone(),
            });
        }
        let Some(attempt) = load_running_attempt_for_claim(&transaction, claim)? else {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "running_attempt",
            });
        };
        let Some(queue_item) = load_queue_item(&transaction, claim.queue_item_id.as_str())? else {
            return Err(DispatchError::CorruptProjection {
                table: "queue_items",
                field: "queue_item_id",
            });
        };
        let input = entry_by_field(&transaction, "event_id", &attempt.event_id)?
            .ok_or(DispatchError::CorruptProjection {
                table: "attempts",
                field: "event_id",
            })?
            .event;
        if queue_item.cancellation_requested_event_id.is_some() {
            let candidates = live_cancelled_events(
                &identities,
                &input,
                &queue_item,
                &attempt,
                &failure.finished_at,
                None,
            );
            let mut events = Vec::new();
            for event in candidates {
                events.push(append_runtime_event(&transaction, event)?.event);
            }
            release_claim_in_transaction(&transaction, claim, "release cancelled attempt claim")?;
            transaction
                .commit()
                .map_err(|database| database_error("commit cancelled attempt", database))?;
            return Ok(events);
        }
        let blocking_effect =
            super::effects::blocking_unsafe_effect_in(&transaction, &queue_item.id)?;
        let (error_message, error_code) = match &blocking_effect {
            Some(effect_key)
                if failure.error_code
                    != crate::state::AttemptFailureCode::UnsafeEffectAmbiguous =>
            {
                (
                    format!(
                        "{} (blocked retry due to unsafe effect {effect_key})",
                        failure.error
                    ),
                    crate::state::AttemptFailureCode::UnsafeEffectAmbiguous,
                )
            }
            _ => (failure.error.clone(), failure.error_code),
        };
        let failure = AttemptFailureFields {
            finished_at: &failure.finished_at,
            error: &error_message,
            error_code,
            retry_policy: failure.retry_policy,
            now_ms,
        };
        let failed = failed_attempt_event(&identities[0], &input, &attempt, &failure);
        let disposition = failed_queue_disposition_event(
            &identities[1],
            &input,
            &queue_item,
            &attempt,
            &failure,
        )?;
        let mut events = Vec::new();
        for event in [failed, disposition] {
            validate_event_identity(&event)?;
            let candidate = event.clone();
            let outcome = append_lifecycle_candidate(&transaction, event)?;
            if !outcome.inserted && !same_lifecycle_intention(&candidate, &outcome.event) {
                return Err(DispatchError::RuntimeEventIdentityCollision {
                    event_id: candidate.id,
                });
            }
            if outcome.inserted {
                index_event(&transaction, &outcome.event)?;
            }
            events.push(outcome.event);
        }
        release_claim_in_transaction(&transaction, claim, "release failed attempt claim")?;
        transaction
            .commit()
            .map_err(|database| database_error("commit attempt failure", database))?;
        Ok(events)
    }

    /// Commits a successful attempt, ordered controls, and queue completion.
    ///
    /// The result is validated before its first journal append. Control
    /// requests are committed in numeric position order between the attempt
    /// and queue terminal facts. A durable cancellation request observed under
    /// the same fence wins and records cancellation instead.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError::ClaimNotCurrent`] for stale ownership,
    /// [`DispatchError::InvalidCompletion`] for malformed proposals, or another
    /// [`DispatchError`] for identity, lifecycle, projection, and storage
    /// failures. Every error leaves the complete success batch unapplied.
    pub fn complete_claimed_attempt(
        &mut self,
        claim: &QueueClaim,
        now_ms: i64,
        identities: &[RuntimeEventIdentity],
        completion: &AttemptCompletion,
    ) -> Result<Vec<Event>, DispatchError> {
        if completion.finished_at.is_empty() {
            return Err(DispatchError::InvalidCompletion {
                field: "finished_at",
            });
        }
        let (completed_at, controls) = completion_controls(completion)?;
        let expected_identities = controls.len() + 2;
        if identities.len() != expected_identities {
            return Err(DispatchError::RuntimeEventIdentityCount {
                expected: expected_identities,
                actual: identities.len(),
            });
        }
        validate_distinct_runtime_identities(identities)?;
        let result = completion_result(completion, &controls)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin attempt completion", database))?;
        if !claim_is_current_in(&transaction, claim, now_ms)? {
            return Err(DispatchError::ClaimNotCurrent {
                queue_item_id: claim.queue_item_id.clone(),
            });
        }
        let Some(attempt) = load_running_attempt_for_claim(&transaction, claim)? else {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "running_attempt",
            });
        };
        let Some(queue_item) = load_queue_item(&transaction, claim.queue_item_id.as_str())? else {
            return Err(DispatchError::CorruptProjection {
                table: "queue_items",
                field: "queue_item_id",
            });
        };
        let input = entry_by_field(&transaction, "event_id", &attempt.event_id)?
            .ok_or(DispatchError::CorruptProjection {
                table: "attempts",
                field: "event_id",
            })?
            .event;
        let cancelled = match completion.disposition {
            AttemptCompletionDisposition::Succeeded => {
                queue_item.cancellation_requested_event_id.is_some()
            }
            AttemptCompletionDisposition::Cancelled => true,
        };
        if cancelled {
            let cancellation_identities = [
                identities[0].clone(),
                identities[identities.len() - 1].clone(),
            ];
            let candidates = live_cancelled_events(
                &cancellation_identities,
                &input,
                &queue_item,
                &attempt,
                &completion.finished_at,
                Some(&result),
            );
            let mut events = Vec::new();
            for event in candidates {
                events.push(append_runtime_event(&transaction, event)?.event);
            }
            release_claim_in_transaction(&transaction, claim, "release completed cancellation")?;
            transaction
                .commit()
                .map_err(|database| database_error("commit completed cancellation", database))?;
            return Ok(events);
        }
        let completed_attempt =
            completed_attempt_event(&identities[0], &input, &attempt, completion, &result);
        let completed_attempt = append_runtime_event(&transaction, completed_attempt)?.event;
        let mut events = vec![completed_attempt.clone()];
        for (control, identity) in controls.iter().zip(&identities[1..identities.len() - 1]) {
            match control {
                AttemptControl::Cancel {
                    handle,
                    reason,
                    source_agent_id,
                    source_session_id,
                    position: _position,
                } => {
                    if source_agent_id != &attempt.target_agent
                        || attempt.session_id.as_ref().map(SessionId::as_str)
                            != Some(source_session_id.as_str())
                    {
                        return Err(DispatchError::CancellationAuthorityMismatch {
                            handle: handle.clone(),
                        });
                    }
                    let resource_kind = resource_kind_for_handle(handle)?;
                    let outcome = cancel_resource_in_transaction(
                        &transaction,
                        handle,
                        reason.as_deref(),
                        Some(source_agent_id),
                        Some(source_session_id),
                        identity,
                        resource_kind,
                    )?;
                    if let Some(event) = outcome.event {
                        events.push(event);
                    }
                }
                AttemptControl::Publish { .. }
                | AttemptControl::Wait { .. }
                | AttemptControl::Watch { .. }
                | AttemptControl::Unwatch { .. }
                | AttemptControl::Ack { .. } => {
                    let event = completion_control_event(
                        identity,
                        control,
                        completed_at,
                        &input,
                        &queue_item,
                        &attempt,
                        &completed_attempt,
                    )?;
                    events.push(append_runtime_event(&transaction, event)?.event);
                }
            }
        }
        let completed_queue = completed_queue_event(
            &identities[identities.len() - 1],
            &input,
            &queue_item,
            &attempt,
            &result,
        );
        events.push(append_runtime_event(&transaction, completed_queue)?.event);
        release_claim_in_transaction(&transaction, claim, "release completed attempt claim")?;
        transaction
            .commit()
            .map_err(|database| database_error("commit attempt completion", database))?;
        Ok(events)
    }
}
