//! Claims, delivers, and settles effects, the egress a session asks the
//! runtime to perform.
//!
//! Every delivery goes through a claim, so an expired or ambiguous delivery is
//! visible instead of silently repeated.

mod index;
mod load;

use ansi_journal::Event;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value};

pub(super) use self::index::index_effect;
use self::load::{EFFECT_COLUMNS, StoredEffect, load_effect, load_effects};
use super::journal::append_runtime_event;
use super::{Dispatch, DispatchError, database_error};
use crate::dispatch::{
    Effect, EffectDeliverySemantics, EffectStatus, EgressDeliveryClaim, RuntimeEventIdentity,
};
use crate::identity::{ClaimToken, QueueItemId};

impl Dispatch {
    /// Returns durable external effects in planning order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be read or
    /// rehydrated as the public typed model.
    pub fn list_effects(&self) -> Result<Vec<Effect>, DispatchError> {
        load_effects(&self.connection)
    }

    /// Returns the first unsafe effect that makes this queue item non-retryable.
    ///
    /// A `started` or `ambiguous` unsafe effect may already have reached its
    /// provider. The caller must fail the new attempt permanently instead of
    /// invoking the agent again.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the effect projection cannot be read.
    pub fn blocking_unsafe_effect(
        &self,
        queue_item_id: &QueueItemId,
    ) -> Result<Option<String>, DispatchError> {
        self.connection
            .query_row(
                "SELECT effect.effect_key
                 FROM effects AS effect
                 JOIN journal_entries AS planned
                   ON planned.event_id = effect.planned_event_id
                 WHERE effect.queue_item_id = ?1
                   AND effect.semantics = 'unsafe_to_retry'
                   AND effect.status IN ('started', 'ambiguous')
                 ORDER BY planned.cursor ASC, effect.effect_key ASC
                 LIMIT 1",
                params![queue_item_id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|database| database_error("read blocking unsafe effect", database))
    }

    /// Claims one ready connector effect in durable planning order.
    ///
    /// The claim only admits planned work or a retry-safe failed effect whose
    /// retry time has passed. It never claims an unsafe ambiguous effect.
    pub fn claim_next_egress_delivery(
        &mut self,
        worker_name: &str,
        token: ClaimToken,
        lease_ms: u64,
        now_ms: i64,
    ) -> Result<Option<(EgressDeliveryClaim, Effect)>, DispatchError> {
        if worker_name.is_empty() || lease_ms == 0 {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "egress_claim",
            });
        }
        let lease_ms =
            i64::try_from(lease_ms).map_err(|_error| DispatchError::InvalidCoordinationInput {
                field: "egress_claim",
            })?;
        let Some(claimed_until) = now_ms.checked_add(lease_ms) else {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "egress_claim",
            });
        };
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin egress delivery claim", database))?;
        let sql = format!(
            "SELECT {EFFECT_COLUMNS}
             FROM effects AS effect
             JOIN journal_entries AS planned
               ON planned.event_id = effect.planned_event_id
             LEFT JOIN effect_claims AS claim
               ON claim.effect_key = effect.effect_key
             WHERE claim.effect_key IS NULL
               AND effect.operation LIKE 'connector:%'
               AND (
                    effect.status = 'planned'
                    OR (effect.status = 'failed' AND effect.available_at <= ?1)
                    OR (
                        effect.status = 'started'
                        AND effect.semantics != 'unsafe_to_retry'
                    )
               )
             ORDER BY planned.cursor ASC, effect.effect_key ASC
             LIMIT 1"
        );
        let stored = transaction
            .query_row(&sql, params![now_ms], StoredEffect::from_row)
            .optional()
            .map_err(|database| database_error("read ready egress delivery", database))?;
        let Some(stored) = stored else {
            transaction.commit().map_err(|database| {
                database_error("commit empty egress delivery claim", database)
            })?;
            return Ok(None);
        };
        let effect = stored.into_model()?;
        transaction
            .execute(
                "INSERT INTO effect_claims (
                    effect_key, worker_name, claim_token, claimed_at, claimed_until
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    effect.key(),
                    worker_name,
                    token.as_str(),
                    now_ms,
                    claimed_until,
                ],
            )
            .map_err(|database| database_error("create egress delivery claim", database))?;
        transaction
            .commit()
            .map_err(|database| database_error("commit egress delivery claim", database))?;
        Ok(Some((
            EgressDeliveryClaim {
                effect_key: effect.key().to_owned(),
                worker_name: worker_name.to_owned(),
                token,
                claimed_until,
            },
            effect,
        )))
    }

    /// Releases expired connector delivery claims for recovery.
    pub fn reconcile_expired_egress_delivery_claims(
        &mut self,
        now_ms: i64,
    ) -> Result<usize, DispatchError> {
        let changed = self
            .connection
            .execute(
                "DELETE FROM effect_claims WHERE claimed_until < ?1",
                params![now_ms],
            )
            .map_err(|database| {
                database_error("recover expired egress delivery claims", database)
            })?;
        Ok(changed)
    }

    /// Returns the next egress retry or claim-expiry deadline.
    pub fn next_egress_deadline_ms(&self, now_ms: i64) -> Result<Option<i64>, DispatchError> {
        let ready = self
            .connection
            .query_row(
                "SELECT MIN(effect.available_at)
                 FROM effects AS effect
                 LEFT JOIN effect_claims AS claim
                   ON claim.effect_key = effect.effect_key
                 WHERE claim.effect_key IS NULL
                   AND effect.operation LIKE 'connector:%'
                   AND effect.status = 'failed'
                   AND effect.available_at > ?1",
                params![now_ms],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map_err(|database| database_error("read next egress retry", database))?;
        let claim = self
            .connection
            .query_row("SELECT MIN(claimed_until) FROM effect_claims", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map_err(|database| database_error("read next egress claim expiry", database))?;
        Ok([ready, claim].into_iter().flatten().min())
    }

    /// Records the external delivery barrier under one live egress claim.
    pub fn start_claimed_egress_delivery(
        &mut self,
        claim: &EgressDeliveryClaim,
        now_ms: i64,
        identity: RuntimeEventIdentity,
    ) -> Result<Effect, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin egress delivery start", database))?;
        let effect = claimed_effect(&transaction, claim, now_ms)?;
        if effect.status() == EffectStatus::Started {
            transaction
                .commit()
                .map_err(|database| database_error("commit recovered egress delivery", database))?;
            return Ok(effect);
        }
        let attempt = effect.delivery_attempts().checked_add(1).ok_or(
            DispatchError::InvalidCoordinationInput {
                field: "delivery_attempt",
            },
        )?;
        let event = effect_event(
            &effect,
            EffectStatus::Started,
            &identity,
            attempt,
            None,
            None,
        );
        let _event = append_runtime_event(&transaction, event)?.event;
        let updated =
            load_effect(&transaction, effect.key())?.ok_or(DispatchError::CorruptProjection {
                table: "effects",
                field: "effect_key",
            })?;
        transaction
            .commit()
            .map_err(|database| database_error("commit egress delivery start", database))?;
        Ok(updated)
    }

    /// Renews one live connector delivery claim.
    pub fn renew_egress_delivery_claim(
        &mut self,
        claim: &EgressDeliveryClaim,
        lease_ms: u64,
        now_ms: i64,
    ) -> Result<bool, DispatchError> {
        let lease_ms =
            i64::try_from(lease_ms).map_err(|_error| DispatchError::InvalidCoordinationInput {
                field: "egress_claim",
            })?;
        let Some(claimed_until) = now_ms.checked_add(lease_ms) else {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "egress_claim",
            });
        };
        let changed = self
            .connection
            .execute(
                "UPDATE effect_claims
                 SET claimed_until = ?1
                 WHERE effect_key = ?2 AND claim_token = ?3 AND claimed_until >= ?4",
                params![
                    claimed_until,
                    claim.effect_key(),
                    claim.token().as_str(),
                    now_ms
                ],
            )
            .map_err(|database| database_error("renew egress delivery claim", database))?;
        Ok(changed > 0)
    }

    /// Completes one started connector effect and releases its claim.
    pub fn complete_claimed_egress_delivery(
        &mut self,
        claim: &EgressDeliveryClaim,
        now_ms: i64,
        identity: RuntimeEventIdentity,
        result: Map<String, Value>,
    ) -> Result<(), DispatchError> {
        self.finish_claimed_egress_delivery(
            claim,
            now_ms,
            identity,
            EffectStatus::Completed,
            result,
            None,
        )
    }

    /// Fails one started connector effect and optionally records its retry time.
    pub fn fail_claimed_egress_delivery(
        &mut self,
        claim: &EgressDeliveryClaim,
        now_ms: i64,
        identity: RuntimeEventIdentity,
        result: Map<String, Value>,
        retry_at: Option<i64>,
    ) -> Result<(), DispatchError> {
        self.finish_claimed_egress_delivery(
            claim,
            now_ms,
            identity,
            EffectStatus::Failed,
            result,
            retry_at,
        )
    }

    /// Marks one unsafe connector effect ambiguous and releases its claim.
    pub fn mark_claimed_egress_delivery_ambiguous(
        &mut self,
        claim: &EgressDeliveryClaim,
        now_ms: i64,
        identity: RuntimeEventIdentity,
        result: Map<String, Value>,
    ) -> Result<(), DispatchError> {
        self.finish_claimed_egress_delivery(
            claim,
            now_ms,
            identity,
            EffectStatus::Ambiguous,
            result,
            None,
        )
    }

    fn finish_claimed_egress_delivery(
        &mut self,
        claim: &EgressDeliveryClaim,
        now_ms: i64,
        identity: RuntimeEventIdentity,
        status: EffectStatus,
        result: Map<String, Value>,
        retry_at: Option<i64>,
    ) -> Result<(), DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin egress delivery finish", database))?;
        let effect = claimed_effect(&transaction, claim, now_ms)?;
        if effect.status() != EffectStatus::Started {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "egress_effect_status",
            });
        }
        if status == EffectStatus::Failed
            && effect.semantics() == EffectDeliverySemantics::UnsafeToRetry
        {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "egress_effect_status",
            });
        }
        let event = effect_event(
            &effect,
            status,
            &identity,
            effect.delivery_attempts(),
            Some(result),
            retry_at,
        );
        let _event = append_runtime_event(&transaction, event)?.event;
        transaction
            .execute(
                "DELETE FROM effect_claims WHERE effect_key = ?1 AND claim_token = ?2",
                params![claim.effect_key(), claim.token().as_str()],
            )
            .map_err(|database| database_error("release egress delivery claim", database))?;
        transaction
            .commit()
            .map_err(|database| database_error("commit egress delivery finish", database))?;
        Ok(())
    }
}

fn claimed_effect(
    connection: &Connection,
    claim: &EgressDeliveryClaim,
    now_ms: i64,
) -> Result<Effect, DispatchError> {
    let current = connection
        .query_row(
            "SELECT 1 FROM effect_claims
             WHERE effect_key = ?1 AND claim_token = ?2 AND claimed_until >= ?3",
            params![claim.effect_key(), claim.token().as_str(), now_ms],
            |_row| Ok(()),
        )
        .optional()
        .map_err(|database| database_error("read egress delivery claim", database))?;
    if current.is_none() {
        return Err(DispatchError::InvalidCoordinationInput {
            field: "egress_claim",
        });
    }
    load_effect(connection, claim.effect_key())?.ok_or(DispatchError::CorruptProjection {
        table: "effects",
        field: "effect_key",
    })
}

fn effect_event(
    effect: &Effect,
    status: EffectStatus,
    identity: &RuntimeEventIdentity,
    delivery_attempt: u32,
    result: Option<Map<String, Value>>,
    retry_at: Option<i64>,
) -> Event {
    let mut payload = Map::new();
    payload.insert("effect_key".to_owned(), Value::String(effect.key.clone()));
    payload.insert(
        "operation".to_owned(),
        Value::String(effect.operation.clone()),
    );
    payload.insert(
        "semantics".to_owned(),
        Value::String(effect_semantics_str(effect.semantics).to_owned()),
    );
    payload.insert("scope".to_owned(), Value::String(effect.scope.clone()));
    payload.insert(
        "queue_item_id".to_owned(),
        effect
            .queue_item_id
            .as_ref()
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null),
    );
    payload.insert("params".to_owned(), Value::Object(effect.params.clone()));
    payload.insert(
        "status".to_owned(),
        Value::String(effect_status_str(status).to_owned()),
    );
    payload.insert("delivery_attempt".to_owned(), Value::from(delivery_attempt));
    if let Some(result) = result {
        payload.insert("result".to_owned(), Value::Object(result));
    }
    if let Some(retry_at) = retry_at {
        payload.insert("retry_at".to_owned(), Value::from(retry_at));
    }
    Event {
        id: identity.id().to_owned(),
        event_type: format!("runtime.effect.{}", effect_status_str(status)),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(effect_idempotency_key(
            status,
            effect.key(),
            Some(delivery_attempt),
        )),
        caused_by: Some(effect.scope.clone()),
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

fn parse_effect_status(value: &str) -> Option<EffectStatus> {
    match value {
        "planned" => Some(EffectStatus::Planned),
        "started" => Some(EffectStatus::Started),
        "completed" => Some(EffectStatus::Completed),
        "failed" => Some(EffectStatus::Failed),
        "ambiguous" => Some(EffectStatus::Ambiguous),
        _ => None,
    }
}

fn effect_status_str(status: EffectStatus) -> &'static str {
    match status {
        EffectStatus::Planned => "planned",
        EffectStatus::Started => "started",
        EffectStatus::Completed => "completed",
        EffectStatus::Failed => "failed",
        EffectStatus::Ambiguous => "ambiguous",
    }
}

fn effect_idempotency_key(
    status: EffectStatus,
    key: &str,
    delivery_attempt: Option<u32>,
) -> String {
    let base = format!("runtime.effect.{}:{key}", effect_status_str(status));
    match delivery_attempt {
        Some(delivery_attempt) => format!("{base}:{delivery_attempt}"),
        None => base,
    }
}

fn effect_status_is_terminal(status: EffectStatus) -> bool {
    matches!(
        status,
        EffectStatus::Completed | EffectStatus::Failed | EffectStatus::Ambiguous
    )
}

fn parse_effect_semantics(value: &str) -> Option<EffectDeliverySemantics> {
    match value {
        "idempotent_with_key" => Some(EffectDeliverySemantics::IdempotentWithKey),
        "connector_deduplicated" => Some(EffectDeliverySemantics::ConnectorDeduplicated),
        "at_least_once" => Some(EffectDeliverySemantics::AtLeastOnce),
        "unsafe_to_retry" => Some(EffectDeliverySemantics::UnsafeToRetry),
        _ => None,
    }
}

fn effect_semantics_str(semantics: EffectDeliverySemantics) -> &'static str {
    match semantics {
        EffectDeliverySemantics::IdempotentWithKey => "idempotent_with_key",
        EffectDeliverySemantics::ConnectorDeduplicated => "connector_deduplicated",
        EffectDeliverySemantics::AtLeastOnce => "at_least_once",
        EffectDeliverySemantics::UnsafeToRetry => "unsafe_to_retry",
    }
}
