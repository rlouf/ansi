//! Routes journal events into queue items and records their lifecycle.
//!
//! Routing is where an event becomes work, so the queue item's identity and
//! lifecycle payload are fixed here before any claim or attempt sees it.

mod index;
mod load;

use std::collections::HashSet;

use ansi_journal::Event;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde_json::{Map, Value};

pub(super) use self::index::{
    index_pending_queue_item, index_queue_item, index_queue_item_cancel_requested,
};
use self::load::queue_status_and_target;
pub(super) use self::load::{
    count_routed_queue_items_for_event, load_queue_item, load_queue_items, load_session_queue_items,
};
use super::journal::{
    append_lifecycle_candidate, append_runtime_event, entry_by_field, same_lifecycle_intention,
    same_logical_event, validate_event_identity,
};
use super::projection::index_event;
use super::resources::wait_takes;
use super::{Dispatch, DispatchError, database_error};
use crate::dispatch::{QueueItem, RoutingOutcome, RuntimeEventIdentity};
use crate::identity::{QueueItemId, SessionId, pending_queue_item_id, queue_item_idempotency_key};
use crate::routing::{Route, route_event};
use crate::state::QueueItemStatus;

impl Dispatch {
    /// Returns one durable queue-item read model.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the projection row cannot be read or
    /// rehydrated as the public typed model.
    pub fn queue_item(&self, id: &QueueItemId) -> Result<Option<QueueItem>, DispatchError> {
        load_queue_item(&self.connection, id.as_str())
    }

    /// Returns all queue items in input-cursor and identity order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be read or
    /// rehydrated as the public typed model.
    pub fn list_queue_items(&self) -> Result<Vec<QueueItem>, DispatchError> {
        load_queue_items(&self.connection)
    }

    /// Returns one session's queue items in input-cursor and identity order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be read or
    /// rehydrated as the public typed model.
    pub fn list_session_queue_items(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<QueueItem>, DispatchError> {
        load_session_queue_items(&self.connection, session_id.as_str())
    }

    /// Counts turns without decoding each queued request.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] if the queue cannot be read.
    pub fn session_turn_count(&self, session: &str) -> Result<usize, DispatchError> {
        let count: i64 = self
            .connection
            .query_row(
                "SELECT count(*) FROM queue_items WHERE session_id = ?1",
                [session],
                |row| row.get(0),
            )
            .map_err(|error| database_error("count session turns", error))?;
        usize::try_from(count).map_err(|_| super::corrupt_projection("queue_items", "session_id"))
    }

    /// Returns a one-based turn in session queue order, or the latest for `None`.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] if the queue item cannot be read or decoded.
    pub fn session_turn(
        &self,
        session: &str,
        number: Option<usize>,
    ) -> Result<Option<QueueItem>, DispatchError> {
        load::session_turn(&self.connection, session, number)
    }

    /// Counts durable queue items routed to a concrete agent for `event_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the projection cannot be read.
    pub fn count_routed_queue_items_for_event(
        &self,
        event_id: &str,
    ) -> Result<usize, DispatchError> {
        count_routed_queue_items_for_event(&self.connection, event_id)
    }

    /// Resolves and persists one ingress event's route plan atomically.
    ///
    /// No match records the unbound item as unhandled. One match binds the
    /// original pending identity directly. Multiple matches close the unbound
    /// barrier before creating one available item per decision. Retrying with
    /// fresh identities returns lifecycle events retained under their stable
    /// idempotency keys.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the ingress event is missing, the number
    /// of explicit runtime identities differs from the route plan, a different
    /// route already committed, session resolution fails, or persistence fails.
    pub fn route_ingress_event(
        &mut self,
        event_id: &str,
        routes: &[Route],
        identities: &[RuntimeEventIdentity],
    ) -> Result<RoutingOutcome, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| database_error("begin route commit", error))?;
        let Some(entry) = entry_by_field(&transaction, "event_id", event_id)? else {
            return Err(DispatchError::IngressEventNotFound {
                event_id: event_id.to_owned(),
            });
        };
        let input = entry.event;
        let mut decisions = planned_decisions(&transaction, &input, routes)?;
        let expected_identities = if decisions.len() > 1 {
            decisions.len() + 1
        } else {
            1
        };
        if identities.len() != expected_identities {
            return Err(DispatchError::RuntimeEventIdentityCount {
                expected: expected_identities,
                actual: identities.len(),
            });
        }
        let mut generated_ids = HashSet::new();
        for identity in identities {
            if !generated_ids.insert(identity.id()) {
                return Err(DispatchError::DuplicateRuntimeEventIdentity {
                    event_id: identity.id().to_owned(),
                });
            }
        }
        let pending_id = pending_queue_item_id(&input.id);
        let lifecycle = lifecycle_for_route(&input, &pending_id, &mut decisions, identities);
        let pending = queue_status_and_target(&transaction, &pending_id)?;
        let already_committed = retained_routing_events(&transaction, &lifecycle)?;
        if let Some(events) = already_committed {
            transaction
                .commit()
                .map_err(|error| database_error("commit route retry", error))?;
            return Ok(RoutingOutcome { decisions, events });
        }
        if pending != Some((QueueItemStatus::Pending, String::new())) {
            return Err(DispatchError::IngressAlreadyRouted { event_id: input.id });
        }

        let mut events = Vec::new();
        for event in lifecycle {
            validate_event_identity(&event)?;
            let candidate = event.clone();
            let outcome = append_lifecycle_candidate(&transaction, event)?;
            if !outcome.inserted && !same_logical_event(&candidate, &outcome.event) {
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
            .map_err(|error| database_error("commit route", error))?;
        Ok(RoutingOutcome { decisions, events })
    }

    /// Returns the route plan [`Dispatch::route_ingress_event`] will commit
    /// for `event_id`, so a caller can supply the identities it needs.
    ///
    /// The plan leaves out a session whose active wait takes the event: that
    /// session receives the event once, as the match of its wait, and not as
    /// a routed turn as well.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the ingress event is missing, session
    /// resolution fails, or a projection cannot be read.
    pub fn route_plan(
        &self,
        event_id: &str,
        routes: &[Route],
    ) -> Result<Vec<crate::routing::RouteDecision>, DispatchError> {
        let Some(entry) = entry_by_field(&self.connection, "event_id", event_id)? else {
            return Err(DispatchError::IngressEventNotFound {
                event_id: event_id.to_owned(),
            });
        };
        planned_decisions(&self.connection, &entry.event, routes)
    }

    /// Returns ingress event ids whose unbound work items still await routing.
    ///
    /// An unbound pending item is a barrier that blocks every later claim, so
    /// a crash between [`Dispatch::ingest_event`] and
    /// [`Dispatch::route_ingress_event`] would stall the queue forever unless
    /// restart recovery can discover these events and re-drive routing in
    /// input order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the queue projection cannot be read.
    pub fn unrouted_ingress_events(&self) -> Result<Vec<String>, DispatchError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT event_id FROM queue_items
                 WHERE status = 'pending' AND target_agent = ''
                 ORDER BY input_cursor ASC",
            )
            .map_err(|error| database_error("prepare unrouted ingress events", error))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| database_error("read unrouted ingress events", error))?;
        let mut event_ids = Vec::new();
        for row in rows {
            let event_id =
                row.map_err(|error| database_error("read unrouted ingress event", error))?;
            event_ids.push(event_id);
        }
        Ok(event_ids)
    }

    /// Re-enqueues a terminal failed, cancelled, or dead-lettered queue item
    /// by appending a `runtime.queue_item.available` fact marked `requeued`.
    ///
    /// Refuses items with a `started` or `ambiguous` `unsafe_to_retry` effect
    /// unless `force` is `true`.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the queue item is missing, not in a
    /// requeueable status, blocked by an unsafe effect without `force`, or
    /// persistence fails.
    pub fn requeue_queue_item(
        &mut self,
        queue_item_id: &QueueItemId,
        identity: RuntimeEventIdentity,
        force: bool,
    ) -> Result<Event, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| database_error("begin requeue", error))?;
        let Some(queue_item) = load_queue_item(&transaction, queue_item_id.as_str())? else {
            return Err(DispatchError::InvalidCoordinationInput {
                field: "queue_item_id",
            });
        };
        if !matches!(
            queue_item.status,
            QueueItemStatus::DeadLettered | QueueItemStatus::Failed | QueueItemStatus::Cancelled
        ) {
            return Err(DispatchError::InvalidCoordinationInput { field: "status" });
        }
        if !force {
            let has_unsafe_blocker = transaction
                .query_row(
                    "SELECT 1 FROM effects
                     WHERE queue_item_id = ?1
                       AND semantics = 'unsafe_to_retry'
                       AND status IN ('started', 'ambiguous')
                     LIMIT 1",
                    [queue_item.id.as_str()],
                    |_row| Ok(()),
                )
                .optional()
                .map_err(|database| {
                    database_error("check unsafe effect before requeue", database)
                })?;
            if has_unsafe_blocker.is_some() {
                return Err(DispatchError::InvalidCoordinationInput {
                    field: "unsafe_effect",
                });
            }
        }
        let input = entry_by_field(&transaction, "event_id", &queue_item.event_id)?
            .ok_or(DispatchError::CorruptProjection {
                table: "queue_items",
                field: "event_id",
            })?
            .event;
        let mut payload = queue_item_payload(&queue_item, QueueItemStatus::Available);
        payload.insert("requeued".to_owned(), Value::Bool(true));
        if !queue_item.lock_keys.is_empty() {
            payload.insert(
                "lock_keys".to_owned(),
                Value::Array(
                    queue_item
                        .lock_keys
                        .iter()
                        .map(|key| Value::String(key.clone()))
                        .collect(),
                ),
            );
        }
        let event = Event {
            id: identity.id().to_owned(),
            event_type: "runtime.queue_item.available".to_owned(),
            source: "ansi".to_owned(),
            payload,
            idempotency_key: Some(format!(
                "queue_item:{}:requeue:{}",
                queue_item.id,
                identity.id()
            )),
            caused_by: Some(queue_item.event_id.clone()),
            session_id: queue_item
                .session_id
                .as_ref()
                .map(ToString::to_string)
                .or(input.session_id),
            run_id: input.run_id,
            turn_id: input.turn_id,
            timestamp_ms: identity.timestamp_ms(),
            cursor: None,
        };
        let retained = append_runtime_event(&transaction, event)?.event;
        transaction
            .commit()
            .map_err(|error| database_error("commit requeue", error))?;
        Ok(retained)
    }
}

/// The decisions routing `input` commits: every matching route, less the
/// sessions whose active wait takes the event.
fn planned_decisions(
    connection: &Connection,
    input: &Event,
    routes: &[Route],
) -> Result<Vec<crate::routing::RouteDecision>, DispatchError> {
    let mut planned = Vec::new();
    for decision in route_event(input, routes)? {
        if !wait_takes(connection, decision.session_id(), input)? {
            planned.push(decision);
        }
    }
    Ok(planned)
}

fn lifecycle_for_route(
    input: &Event,
    pending_id: &QueueItemId,
    decisions: &mut [crate::routing::RouteDecision],
    identities: &[RuntimeEventIdentity],
) -> Vec<Event> {
    let mut events = Vec::new();
    if decisions.is_empty() {
        events.push(queue_lifecycle_event(
            &identities[0],
            input,
            QueueLifecycleFields {
                queue_item_id: pending_id,
                target_agent: "",
                status: QueueItemStatus::Unhandled,
                session_id: None,
                project_revision: None,
                lock_keys: &[],
            },
        ));
        return events;
    }
    if decisions.len() == 1 {
        decisions[0].bind_queue_item_id(pending_id.clone());
        events.push(queue_lifecycle_event(
            &identities[0],
            input,
            QueueLifecycleFields {
                queue_item_id: pending_id,
                target_agent: decisions[0].agent_id(),
                status: QueueItemStatus::Available,
                session_id: Some(decisions[0].session_id()),
                project_revision: decisions[0].project_revision(),
                lock_keys: decisions[0].lock_keys(),
            },
        ));
        return events;
    }

    events.push(queue_lifecycle_event(
        &identities[0],
        input,
        QueueLifecycleFields {
            queue_item_id: pending_id,
            target_agent: "",
            status: QueueItemStatus::Completed,
            session_id: None,
            project_revision: None,
            lock_keys: &[],
        },
    ));
    for index in 0..decisions.len() {
        let decision = &decisions[index];
        events.push(queue_lifecycle_event(
            &identities[index + 1],
            input,
            QueueLifecycleFields {
                queue_item_id: decision.queue_item_id(),
                target_agent: decision.agent_id(),
                status: QueueItemStatus::Available,
                session_id: Some(decision.session_id()),
                project_revision: decision.project_revision(),
                lock_keys: decision.lock_keys(),
            },
        ));
    }
    events
}

pub(super) struct QueueLifecycleFields<'a> {
    pub(super) queue_item_id: &'a QueueItemId,
    pub(super) target_agent: &'a str,
    pub(super) status: QueueItemStatus,
    pub(super) session_id: Option<&'a SessionId>,
    pub(super) project_revision: Option<&'a str>,
    pub(super) lock_keys: &'a [String],
}

pub(super) fn queue_lifecycle_event(
    identity: &RuntimeEventIdentity,
    input: &Event,
    fields: QueueLifecycleFields<'_>,
) -> Event {
    let QueueLifecycleFields {
        queue_item_id,
        target_agent,
        status,
        session_id,
        project_revision,
        lock_keys,
    } = fields;
    let mut payload = Map::new();
    payload.insert(
        "queue_item_id".to_owned(),
        Value::String(queue_item_id.to_string()),
    );
    payload.insert("event_id".to_owned(), Value::String(input.id.clone()));
    payload.insert(
        "target_agent".to_owned(),
        Value::String(target_agent.to_owned()),
    );
    payload.insert("status".to_owned(), Value::String(status.to_string()));
    if let Some(session_id) = session_id {
        payload.insert(
            "session_id".to_owned(),
            Value::String(session_id.to_string()),
        );
    }
    if let Some(project_revision) = project_revision {
        payload.insert(
            "project_revision".to_owned(),
            Value::String(project_revision.to_owned()),
        );
    }
    if !lock_keys.is_empty() {
        let mut values = Vec::new();
        for lock_key in lock_keys {
            values.push(Value::String(lock_key.clone()));
        }
        payload.insert("lock_keys".to_owned(), Value::Array(values));
    }
    Event {
        id: identity.id().to_owned(),
        event_type: format!("runtime.queue_item.{status}"),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(queue_item_idempotency_key(&input.id, target_agent, status)),
        caused_by: Some(input.id.clone()),
        session_id: session_id
            .map(ToString::to_string)
            .or_else(|| input.session_id.clone()),
        run_id: input.run_id.clone(),
        turn_id: input.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

fn retained_routing_events(
    connection: &Connection,
    candidates: &[Event],
) -> Result<Option<Vec<Event>>, DispatchError> {
    let mut retained = Vec::new();
    let mut missing = 0;
    for candidate in candidates {
        let Some(idempotency_key) = &candidate.idempotency_key else {
            return Err(DispatchError::InvalidLifecycleEvent {
                event_id: candidate.id.clone(),
                field: "idempotency_key",
            });
        };
        let entry = entry_by_field(connection, "idempotency_key", idempotency_key)?;
        match entry {
            Some(entry) => {
                if !same_lifecycle_intention(candidate, &entry.event) {
                    return Err(DispatchError::IngressAlreadyRouted {
                        event_id: candidate.caused_by.clone().unwrap_or_default(),
                    });
                }
                retained.push(entry.event);
            }
            None => missing += 1,
        }
    }
    if missing == candidates.len() {
        return Ok(None);
    }
    if missing != 0 {
        return Err(DispatchError::IngressAlreadyRouted {
            event_id: candidates[0].caused_by.clone().unwrap_or_default(),
        });
    }
    Ok(Some(retained))
}

pub(super) fn queue_item_payload(
    queue_item: &QueueItem,
    status: QueueItemStatus,
) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert(
        "queue_item_id".to_owned(),
        Value::String(queue_item.id.to_string()),
    );
    payload.insert(
        "event_id".to_owned(),
        Value::String(queue_item.event_id.clone()),
    );
    payload.insert(
        "target_agent".to_owned(),
        Value::String(queue_item.target_agent.clone()),
    );
    payload.insert("status".to_owned(), Value::String(status.to_string()));
    if let Some(session_id) = &queue_item.session_id {
        payload.insert(
            "session_id".to_owned(),
            Value::String(session_id.to_string()),
        );
    }
    if let Some(project_revision) = &queue_item.project_revision {
        payload.insert(
            "project_revision".to_owned(),
            Value::String(project_revision.clone()),
        );
    }
    payload
}
