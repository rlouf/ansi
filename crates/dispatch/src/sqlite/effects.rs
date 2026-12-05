//! Queries and indexes durable external effects recorded by agent tool runs.

mod index;
mod load;

use rusqlite::{Connection, OptionalExtension, params};

pub(super) use self::index::index_effect;
use self::load::load_effects;
use super::{Dispatch, DispatchError, database_error};
use crate::dispatch::{Effect, EffectDeliverySemantics, EffectStatus};
use crate::identity::QueueItemId;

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
        blocking_unsafe_effect_in(&self.connection, queue_item_id)
    }
}

pub(super) fn blocking_unsafe_effect_in(
    connection: &Connection,
    queue_item_id: &QueueItemId,
) -> Result<Option<String>, DispatchError> {
    connection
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
