//! Closes attempts whose claim expired before they finished.
//!
//! A worker that stalls or dies past its lease leaves its attempt `running`
//! with no claim to finish it, and fencing rightly refuses its late result.
//! Without this, the attempt stays running forever, its session reads as
//! running, and a re-claim starts another attempt beside it that no retry
//! limit counts. Claiming skips an item while it has a running attempt, so
//! the attempt must be closed here first: as cancelled when cancellation was
//! requested, otherwise as failed under the item's retry policy, which
//! either makes it available again or dead-letters it.

use ansi_journal::Event;
use rusqlite::{OptionalExtension, TransactionBehavior};

use super::attempts::{
    AttemptFailureFields, failed_attempt_event, failed_queue_disposition_event,
    load_latest_running_attempt,
};
use super::cancellation::live_cancelled_events;
use super::coordination::reconcile_expired_in_transaction;
use super::journal::{
    append_lifecycle_candidate, entry_by_field, same_lifecycle_intention, validate_event_identity,
};
use super::projection::index_event;
use super::routing::load_queue_item;
use super::{Dispatch, DispatchError, corrupt_projection, database_error};
use crate::dispatch::RuntimeEventIdentity;
use crate::identity::QueueItemId;
use crate::state::{AttemptFailureCode, QueueItemStatus, RetryPolicy};

/// The error recorded on an attempt whose claim expired before it finished.
const ABANDONED_ATTEMPT_ERROR: &str = "the attempt's claim expired before it finished";

impl Dispatch {
    /// Closes the oldest running attempt whose item no live claim holds.
    ///
    /// Expired claims are reconciled first, in the same immediate
    /// transaction. An attempt whose item has a cancellation request is
    /// recorded as cancelled with its item. Otherwise it is recorded as
    /// failed with [`AttemptFailureCode::AgentExecutionFailed`], and the retry
    /// policy `retry_policy` returns for the item's target agent decides
    /// whether the item becomes available again or is dead-lettered. An item
    /// already terminal, or an attempt older than its item's latest, only has
    /// the attempt closed. Call it until it returns
    /// `None`; until then the item cannot be claimed.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] for duplicate identities, an empty
    /// `finished_at`, corrupt projections, lifecycle failures, or storage
    /// errors.
    pub fn recover_next_abandoned_attempt(
        &mut self,
        now_ms: i64,
        identities: [RuntimeEventIdentity; 2],
        finished_at: &str,
        retry_policy: impl Fn(&str) -> RetryPolicy,
    ) -> Result<Option<Vec<Event>>, DispatchError> {
        self.recover_next_abandoned_attempt_with_revision(
            now_ms,
            identities,
            finished_at,
            |agent, _revision| retry_policy(agent),
        )
    }

    /// Like [`Dispatch::recover_next_abandoned_attempt`], passing each abandoned
    /// queue item's pinned project revision alongside its target agent slug.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] for duplicate identities, an empty
    /// `finished_at`, corrupt projections, lifecycle failures, or storage
    /// errors.
    pub fn recover_next_abandoned_attempt_with_revision(
        &mut self,
        now_ms: i64,
        identities: [RuntimeEventIdentity; 2],
        finished_at: &str,
        retry_policy: impl Fn(&str, Option<&str>) -> RetryPolicy,
    ) -> Result<Option<Vec<Event>>, DispatchError> {
        if finished_at.is_empty() {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "finished_at",
            });
        }
        if identities[0].id() == identities[1].id() {
            return Err(DispatchError::DuplicateRuntimeEventIdentity {
                event_id: identities[0].id().to_owned(),
            });
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin abandoned attempt recovery", database))?;
        reconcile_expired_in_transaction(&transaction, now_ms)?;
        let queue_item_id = transaction
            .query_row(
                "SELECT attempt.queue_item_id
                 FROM attempts AS attempt
                 JOIN queue_items AS queue
                   ON queue.queue_item_id = attempt.queue_item_id
                 WHERE attempt.status = 'running'
                   AND NOT EXISTS (
                     SELECT 1 FROM queue_claims AS claim
                     WHERE claim.queue_item_id = attempt.queue_item_id
                   )
                 ORDER BY queue.input_cursor ASC, attempt.attempt_number ASC
                 LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|database| database_error("select abandoned attempt", database))?;
        let Some(queue_item_id) = queue_item_id else {
            transaction.commit().map_err(|database| {
                database_error("commit empty abandoned attempt recovery", database)
            })?;
            return Ok(None);
        };
        let queue_item_id: QueueItemId = queue_item_id
            .parse()
            .map_err(|_error| corrupt_projection("attempts", "queue_item_id"))?;
        let attempt = load_latest_running_attempt(&transaction, &queue_item_id)?
            .ok_or(corrupt_projection("attempts", "status"))?;
        let queue_item = load_queue_item(&transaction, queue_item_id.as_str())?
            .ok_or(corrupt_projection("queue_items", "queue_item_id"))?;
        let input = entry_by_field(&transaction, "event_id", &attempt.event_id)?
            .ok_or(corrupt_projection("attempts", "event_id"))?
            .event;
        let policy = retry_policy(
            &queue_item.target_agent,
            queue_item.project_revision.as_deref(),
        );
        let blocking_effect =
            super::effects::blocking_unsafe_effect_in(&transaction, &queue_item.id)?;
        let (error_message, error_code) = match &blocking_effect {
            Some(effect_key) => (
                format!(
                    "{ABANDONED_ATTEMPT_ERROR} (blocked retry due to unsafe effect {effect_key})"
                ),
                AttemptFailureCode::UnsafeEffectAmbiguous,
            ),
            None => (
                ABANDONED_ATTEMPT_ERROR.to_owned(),
                AttemptFailureCode::AgentExecutionFailed,
            ),
        };
        let failure = AttemptFailureFields {
            finished_at,
            error: &error_message,
            error_code,
            retry_policy: policy,
            now_ms,
        };
        // Journals written before claiming skipped running attempts can hold
        // an older attempt left running beside a later one. Only the item's
        // latest attempt decides its fate; an older one is closed alone.
        let latest = attempt.attempt_number == queue_item.attempt_count;
        let candidates = match queue_item.status {
            QueueItemStatus::Available | QueueItemStatus::Claimed
                if latest && queue_item.cancellation_requested_event_id.is_some() =>
            {
                live_cancelled_events(
                    &identities,
                    &input,
                    &queue_item,
                    &attempt,
                    finished_at,
                    None,
                )
                .to_vec()
            }
            QueueItemStatus::Available | QueueItemStatus::Claimed if latest => {
                // Reconciliation made the item available without a journal
                // fact; its last recorded state is still `claimed`, which is
                // where the failure's retry or dead-letter decision starts.
                transaction
                    .execute(
                        "UPDATE queue_items SET status = 'claimed'
                         WHERE queue_item_id = ?1",
                        [queue_item_id.as_str()],
                    )
                    .map_err(|database| database_error("restore abandoned claim", database))?;
                vec![
                    failed_attempt_event(&identities[0], &input, &attempt, &failure),
                    failed_queue_disposition_event(
                        &identities[1],
                        &input,
                        &queue_item,
                        &attempt,
                        &failure,
                    )?,
                ]
            }
            _terminal_or_superseded => vec![failed_attempt_event(
                &identities[0],
                &input,
                &attempt,
                &failure,
            )],
        };
        let mut events = Vec::new();
        for event in candidates {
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
            .commit()
            .map_err(|database| database_error("commit abandoned attempt recovery", database))?;
        Ok(Some(events))
    }
}
