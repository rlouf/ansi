//! Creates, matches, times out, and cancels waits and deferred publications.
//!
//! Both are resources a session holds on the clock or on a future event, so
//! due-time scanning and cancellation authority are decided in one place.

mod events;
mod index;
mod load;
mod mailbox;

use std::collections::{BTreeMap, BTreeSet};

use ansi_journal::{Event, EventFilter};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use self::events::{
    Mail, deferred_publication_cancelled_event, deferred_publication_event,
    deferred_publication_published_event, wait_cancelled_event, wait_continuation_event,
    wait_matched_event, wait_timed_out_event,
};
pub(super) use self::index::{index_deferred_publication, index_wait};
use self::load::{
    DEFERRED_PUBLICATION_COLUMNS, StoredDeferredPublication, StoredWait, WAIT_COLUMNS,
    load_deferred_publication, load_deferred_publications, load_wait,
};
pub(super) use self::load::{load_waits, load_waits_for_session};
pub use self::mailbox::MAX_WATCHES;
use self::mailbox::{Listener, active_watches, mail_of_watches, watch_accepts};
pub(super) use self::mailbox::{consume_input, index_mailbox_consumed, index_watch, turn_ended};
use super::journal::{
    append_runtime_event, entry_by_field, load_entries_matching,
    validate_distinct_runtime_identities,
};
use super::{Dispatch, DispatchError, corrupt_projection, database_error};
use crate::dispatch::{
    DeferredPublication, DeferredPublicationStatus, MailMessage, ResourceCancellationOutcome,
    ResourceCancellationStatus, ResourceKind, RuntimeEventIdentity, Wait, WaitArm, WaitMode,
    WaitStatus, Watch,
};
use crate::identity::SessionId;

/// How many events one wait takes with it when it resumes its session.
const MAIL_PER_WAIT: usize = 32;

/// What the delivery passes have already read, so the next one reads only
/// what the journal has gained since.
///
/// It is a cache and holds nothing durable: a pass given a fresh one reads
/// what each active wait listens to from the start, and resumes no session
/// twice, because a wait that was satisfied is no longer active.
#[derive(Debug, Default)]
pub struct MailScan {
    /// The journal position the last pass ended at.
    head: u64,
    /// What has been read for each active wait, by handle.
    waits: BTreeMap<String, WaitScan>,
}

/// One wait as the passes have read it so far.
#[derive(Debug, Default)]
struct WaitScan {
    /// The journal position the wait was read up to.
    read: u64,
    /// The mail found so far. A wait that needs every arm keeps what its
    /// satisfied arms received while it waits for the others.
    found: Vec<Mail>,
}

impl Dispatch {
    /// Resumes every session whose wait is satisfied by what the journal
    /// holds.
    ///
    /// A wait listens from the position its turn took its input at, so an
    /// event that arrived while the turn was still running satisfies it as
    /// soon as the turn has committed. One pass looks at every active wait
    /// and, for each one that has mail, appends the matched fact and the
    /// continuation queue item. Everything that had arrived for the wait goes
    /// with it, oldest first, up to a bound. The whole pass is one
    /// transaction.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when an identity cannot be generated, a
    /// projection is corrupt, or the pass cannot be persisted.
    pub fn deliver_mail<F>(
        &mut self,
        scan: &mut MailScan,
        mut next_identity: F,
    ) -> Result<Vec<Event>, DispatchError>
    where
        F: FnMut() -> Result<RuntimeEventIdentity, DispatchError>,
    {
        // A journal that has not grown holds no new mail and no new wait.
        if journal_head_cursor(&self.connection)? == scan.head {
            return Ok(Vec::new());
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin mail delivery", database))?;
        let head = routed_head(&transaction, journal_head_cursor(&transaction)?)?;
        let waits = active_waits(&transaction)?;
        let arrived = if waits.is_empty() {
            BTreeSet::new()
        } else {
            event_types_after(&transaction, scan.head)?
        };
        // The cache changes only once the pass has committed, so a pass that
        // fails leaves it describing what the journal really holds.
        let mut events = Vec::new();
        let mut read = BTreeMap::new();
        for wait in &waits {
            let known = scan.waits.get(&wait.handle);
            let mut found = known.map(|known| known.found.clone()).unwrap_or_default();
            // A wait read up to the last pass has new mail only if an event
            // of one of its types was journaled since.
            let news = wait
                .arms
                .iter()
                .any(|arm| arrived.contains(&arm.event_type))
                || (wait.arms.iter().any(WaitArm::is_mailbox)
                    && active_watches(&transaction, &wait.session_id)?
                        .iter()
                        .any(|watch| arrived.contains(&watch.event_type)));
            let behind = known.is_none_or(|known| known.read < scan.head);
            if behind || news {
                let read = known.map_or(0, |known| known.read);
                let after = read.max(earliest_from(wait));
                merge_mail(
                    &mut found,
                    mail_for_wait(&transaction, wait, after, read, head)?,
                );
            }
            if !wait_is_satisfied(wait, &found) {
                read.insert(wait.handle.clone(), WaitScan { read: head, found });
                continue;
            }
            let omitted = found.len().saturating_sub(MAIL_PER_WAIT);
            found.truncate(MAIL_PER_WAIT);
            let identities = [next_identity()?, next_identity()?];
            validate_distinct_runtime_identities(&identities)?;
            let matched = wait_matched_event(&identities[0], wait, &found, omitted);
            let matched = append_runtime_event(&transaction, matched)?.event;
            let continuation = wait_continuation_event(&identities[1], wait, &matched);
            let continuation = append_runtime_event(&transaction, continuation)?.event;
            events.extend([matched, continuation]);
        }
        transaction
            .commit()
            .map_err(|database| database_error("commit mail delivery", database))?;
        scan.head = head;
        scan.waits = read;
        Ok(events)
    }

    /// Returns the waits that are still active, in creation order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projected wait cannot be read.
    pub fn list_active_waits(&self) -> Result<Vec<Wait>, DispatchError> {
        active_waits(&self.connection)
    }

    /// Returns the standing watches of `session_id`, oldest first.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projected watch cannot be read.
    pub fn list_watches(&self, session_id: &SessionId) -> Result<Vec<Watch>, DispatchError> {
        active_watches(&self.connection, session_id)
    }

    /// Returns the mail of `session_id`, oldest first: every journaled event
    /// one of its standing watches caught and the session has not consumed.
    ///
    /// Reading consumes nothing. `staged` adds watches that are not
    /// journaled yet and `removed` hides watches by handle, so a running
    /// turn sees the mailbox as its own staged changes will leave it. At
    /// most `limit` messages are returned, with whether there are more, and
    /// the journal is read only as far as that takes.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection or a journal entry cannot
    /// be read.
    pub fn mailbox(
        &self,
        session_id: &SessionId,
        staged: &[Watch],
        removed: &[String],
        limit: usize,
    ) -> Result<(Vec<MailMessage>, bool), DispatchError> {
        let mut watches = active_watches(&self.connection, session_id)?;
        watches.retain(|watch| !removed.contains(&watch.handle));
        watches.extend(staged.iter().cloned());
        mail_of_watches(&self.connection, session_id, &watches, 0, limit)
    }

    /// Removes a standing watch outside a turn, as the runtime does for a
    /// session that was cancelled or interrupted with its tree.
    ///
    /// Returns the `runtime.watch.removed` fact, or `None` when no active
    /// watch has that handle.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the removal cannot be persisted.
    pub fn remove_watch(
        &mut self,
        handle: &str,
        reason: &str,
        identity: &RuntimeEventIdentity,
    ) -> Result<Option<Event>, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin watch removal", database))?;
        let owner: Option<String> = transaction
            .query_row(
                "SELECT session_id FROM watches WHERE handle = ?1 AND status = 'active'",
                params![handle],
                |row| row.get(0),
            )
            .optional()
            .map_err(|database| database_error("read watch owner", database))?;
        let Some(session_id) = owner else {
            return Ok(None);
        };
        let mut payload = serde_json::Map::new();
        payload.insert("handle".to_owned(), handle.into());
        payload.insert("session_id".to_owned(), session_id.clone().into());
        payload.insert("reason".to_owned(), reason.into());
        let removed = append_runtime_event(
            &transaction,
            Event {
                id: identity.id().to_owned(),
                event_type: "runtime.watch.removed".to_owned(),
                source: "ansi".to_owned(),
                payload,
                idempotency_key: Some(format!("watch.removed:{handle}")),
                caused_by: None,
                session_id: Some(session_id),
                run_id: None,
                turn_id: None,
                timestamp_ms: identity.timestamp_ms(),
                cursor: None,
            },
        )?
        .event;
        transaction
            .commit()
            .map_err(|database| database_error("commit watch removal", database))?;
        Ok(Some(removed))
    }

    /// Returns the sessions that hold an active wait.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the projection cannot be read.
    pub fn waiting_sessions(&self) -> Result<BTreeSet<String>, DispatchError> {
        let mut statement = self
            .connection
            .prepare("SELECT session_id FROM waits WHERE status = 'active'")
            .map_err(|database| database_error("prepare waiting sessions", database))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|database| database_error("read waiting sessions", database))?;
        let mut sessions = BTreeSet::new();
        for row in rows {
            sessions
                .insert(row.map_err(|database| database_error("read waiting session", database))?);
        }
        Ok(sessions)
    }

    /// Returns durable waits in creation order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be read or
    /// rehydrated as the public typed model.
    pub fn list_waits(&self) -> Result<Vec<Wait>, DispatchError> {
        load_waits(&self.connection)
    }

    /// Returns durable deferred publications in due-time order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be read or
    /// rehydrated as the public typed model.
    pub fn list_deferred_publications(&self) -> Result<Vec<DeferredPublication>, DispatchError> {
        load_deferred_publications(&self.connection)
    }

    /// Returns the earliest future durable maintenance deadline.
    ///
    /// The result includes active wait deadlines, pending deferred
    /// publications, future queue availability, and live queue-claim deadlines.
    /// A caller must still scan durable state after it wakes because this value
    /// is only a timer hint.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be read.
    pub fn next_deadline_ms(&self, now_ms: i64) -> Result<Option<i64>, DispatchError> {
        let wait = next_future_wait_deadline(&self.connection, now_ms)?;
        let publication = next_future_publication_deadline(&self.connection, now_ms)?;
        let queue = next_future_queue_deadline(&self.connection, now_ms)?;
        let claim = next_future_claim_deadline(&self.connection, now_ms)?;
        Ok([wait, publication, queue, claim]
            .into_iter()
            .flatten()
            .min())
    }

    /// Reports whether a wait or deferred publication needs immediate advance.
    ///
    /// A runtime uses this after a bounded [`Dispatch::advance_due`] call. It
    /// prevents a large due set from waiting for a later external command.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when durable due state cannot be read.
    pub fn has_due_maintenance(&self, now_ms: i64) -> Result<bool, DispatchError> {
        Ok(next_due_wait(&self.connection, now_ms)?.is_some()
            || next_due_deferred_publication(&self.connection, now_ms)?.is_some())
    }

    /// Advances bounded due work with caller-supplied durable identities.
    ///
    /// The command consumes due waits and deferred publications in deadline
    /// order. It makes no wall-clock assumptions beyond `now_ms`. The caller
    /// must invoke it again when the return value reaches `limit`.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when identities, projected state, or a
    /// durable transition cannot be created.
    pub fn advance_due<F>(
        &mut self,
        now_ms: i64,
        limit: usize,
        mut next_identity: F,
    ) -> Result<Vec<Event>, DispatchError>
    where
        F: FnMut() -> Result<RuntimeEventIdentity, DispatchError>,
    {
        let mut events = Vec::new();
        for _ in 0..limit {
            let wait = next_due_wait(&self.connection, now_ms)?;
            let publication = next_due_deferred_publication(&self.connection, now_ms)?;
            let Some(kind) = DueKind::next(wait.as_ref(), publication.as_ref()) else {
                break;
            };
            let advanced = match kind {
                DueKind::Wait => self
                    .timeout_next_due_wait(now_ms, [next_identity()?, next_identity()?])?
                    .expect("a due wait remained available to the dispatch owner"),
                DueKind::Publication => {
                    let publication = publication
                        .as_ref()
                        .expect("a due publication remained available to the dispatch owner");
                    let probe = RuntimeEventIdentity::new("runtime_due_probe", now_ms).map_err(
                        |error| DispatchError::InvalidCoordinationInput {
                            field: error.resource(),
                        },
                    )?;
                    let published = deferred_publication_event(&probe, publication);
                    let wait_count = matching_waits(&self.connection, &published)?.len();
                    let identity_count = 2 + wait_count * 2;
                    let mut identities = Vec::with_capacity(identity_count);
                    for _ in 0..identity_count {
                        identities.push(next_identity()?);
                    }
                    self.publish_next_due_deferred_publication(now_ms, &identities)?
                        .expect("a due publication remained available to the dispatch owner")
                }
            };
            events.extend(advanced);
        }
        Ok(events)
    }

    /// Resumes every active wait matched by one retained external event,
    /// generating runtime identities on demand via `next_identity`.
    ///
    /// Matching compares the exact event type, every authored top-level
    /// payload field, and every `where` predicate, and requires the event to
    /// lie after the position the wait listens from.
    /// All matched facts and continuation queue items commit in one
    /// transaction.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the input event is missing, an identity
    /// cannot be generated, or persistence cannot commit the complete batch.
    pub fn resume_waits_for_event_with<F>(
        &mut self,
        event_id: &str,
        mut next_identity: F,
    ) -> Result<Vec<Event>, DispatchError>
    where
        F: FnMut() -> Result<RuntimeEventIdentity, DispatchError>,
    {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin wait matching", database))?;
        let input = entry_by_field(&transaction, "event_id", event_id)?
            .ok_or_else(|| DispatchError::IngressEventNotFound {
                event_id: event_id.to_owned(),
            })?
            .event;
        let waits = if input.event_type.starts_with("runtime.") {
            Vec::new()
        } else {
            matching_waits(&transaction, &input)?
        };
        let mut identities = Vec::with_capacity(waits.len() * 2);
        for _ in 0..waits.len() * 2 {
            identities.push(next_identity()?);
        }
        validate_distinct_runtime_identities(&identities)?;
        let mut events = Vec::with_capacity(identities.len());
        for ((wait, mail), pair) in waits.iter().zip(identities.as_chunks::<2>().0) {
            let matched = wait_matched_event(&pair[0], wait, mail, 0);
            let matched = append_runtime_event(&transaction, matched)?.event;
            let continuation = wait_continuation_event(&pair[1], wait, &matched);
            let continuation = append_runtime_event(&transaction, continuation)?.event;
            events.extend([matched, continuation]);
        }
        transaction
            .commit()
            .map_err(|database| database_error("commit wait matching", database))?;
        Ok(events)
    }

    /// Resumes every active wait matched by one retained external event.
    ///
    /// Matching compares the exact event type, every authored top-level
    /// payload field, and every `where` predicate. All matched facts and
    /// continuation queue items commit in one transaction, so a retry observes
    /// no active work and returns empty.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the input event is missing, reserved,
    /// the identity count is not twice the number of matches, or persistence
    /// cannot commit the complete batch.
    pub fn resume_waits_for_event(
        &mut self,
        event_id: &str,
        identities: &[RuntimeEventIdentity],
    ) -> Result<Vec<Event>, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin wait matching", database))?;
        let input = entry_by_field(&transaction, "event_id", event_id)?
            .ok_or_else(|| DispatchError::IngressEventNotFound {
                event_id: event_id.to_owned(),
            })?
            .event;
        let waits = if input.event_type.starts_with("runtime.") {
            Vec::new()
        } else {
            matching_waits(&transaction, &input)?
        };
        let expected_identities = waits.len() * 2;
        if identities.len() != expected_identities {
            return Err(DispatchError::RuntimeEventIdentityCount {
                expected: expected_identities,
                actual: identities.len(),
            });
        }
        validate_distinct_runtime_identities(identities)?;
        let mut events = Vec::with_capacity(expected_identities);
        for ((wait, mail), identities) in waits.iter().zip(identities.as_chunks::<2>().0) {
            let matched = wait_matched_event(&identities[0], wait, mail, 0);
            let matched = append_runtime_event(&transaction, matched)?.event;
            let continuation = wait_continuation_event(&identities[1], wait, &matched);
            let continuation = append_runtime_event(&transaction, continuation)?.event;
            events.extend([matched, continuation]);
        }
        transaction
            .commit()
            .map_err(|database| database_error("commit wait matching", database))?;
        Ok(events)
    }

    /// Resumes the oldest active wait whose deadline has passed.
    ///
    /// The timeout fact and continuation queue item share one immediate
    /// transaction. `None` means no active wait is due at `now_ms`.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the identities collide, a projected wait
    /// is corrupt, or the complete transaction cannot be persisted.
    pub fn timeout_next_due_wait(
        &mut self,
        now_ms: i64,
        identities: [RuntimeEventIdentity; 2],
    ) -> Result<Option<Vec<Event>>, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin wait timeout", database))?;
        let Some(wait) = next_due_wait(&transaction, now_ms)? else {
            transaction
                .commit()
                .map_err(|database| database_error("commit empty wait timeout", database))?;
            return Ok(None);
        };
        validate_distinct_runtime_identities(&identities)?;
        // What a set had received when its deadline passed goes with it.
        let mail = mail_for_wait(&transaction, &wait, earliest_from(&wait), 0, u64::MAX)?;
        let timed_out = wait_timed_out_event(&identities[0], &wait, &mail)?;
        let timed_out = append_runtime_event(&transaction, timed_out)?.event;
        let continuation = wait_continuation_event(&identities[1], &wait, &timed_out);
        let continuation = append_runtime_event(&transaction, continuation)?.event;
        transaction
            .commit()
            .map_err(|database| database_error("commit wait timeout", database))?;
        Ok(Some(vec![timed_out, continuation]))
    }

    /// Cancels one active wait or pending one-shot publication by handle.
    ///
    /// Optional agent and session identities constrain the operation to the
    /// resource's recorded owner. A terminal resource reports the fact that
    /// won without appending another event.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] for an invalid or unknown handle, an ownership
    /// mismatch, an empty reason, corrupt projected state, or storage failure.
    pub fn cancel_resource(
        &mut self,
        handle: &str,
        reason: Option<&str>,
        source_agent_id: Option<&str>,
        source_session_id: Option<&str>,
        identity: RuntimeEventIdentity,
    ) -> Result<ResourceCancellationOutcome, DispatchError> {
        if reason == Some("") {
            return Err(DispatchError::InvalidCoordinationInput { field: "reason" });
        }
        let resource_kind = resource_kind_for_handle(handle)?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin resource cancellation", database))?;
        let outcome = cancel_resource_in_transaction(
            &transaction,
            handle,
            reason,
            source_agent_id,
            source_session_id,
            &identity,
            resource_kind,
        )?;
        transaction
            .commit()
            .map_err(|database| database_error("commit resource cancellation", database))?;
        Ok(outcome)
    }

    /// Publishes the oldest pending deferred publication whose due time has passed.
    ///
    /// The published event, any wait resumptions it triggers, and the
    /// publication terminal fact share one transaction. `None` means no
    /// publication is due.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when explicit identities do not cover the
    /// publication, every wait continuation, and the terminal fact, or when
    /// the complete transaction cannot be persisted.
    pub fn publish_next_due_deferred_publication(
        &mut self,
        now_ms: i64,
        identities: &[RuntimeEventIdentity],
    ) -> Result<Option<Vec<Event>>, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin deferred publication", database))?;
        let Some(publication) = next_due_deferred_publication(&transaction, now_ms)? else {
            if !identities.is_empty() {
                return Err(DispatchError::RuntimeEventIdentityCount {
                    expected: 0,
                    actual: identities.len(),
                });
            }
            transaction.commit().map_err(|database| {
                database_error("commit empty deferred publication poll", database)
            })?;
            return Ok(None);
        };
        if identities.len() < 2 {
            return Err(DispatchError::RuntimeEventIdentityCount {
                expected: 2,
                actual: identities.len(),
            });
        }
        let published = deferred_publication_event(&identities[0], &publication);
        let waits = matching_waits(&transaction, &published)?;
        let expected_identities = 2 + waits.len() * 2;
        if identities.len() != expected_identities {
            return Err(DispatchError::RuntimeEventIdentityCount {
                expected: expected_identities,
                actual: identities.len(),
            });
        }
        validate_distinct_runtime_identities(identities)?;
        let published = append_runtime_event(&transaction, published)?.event;
        let mut events = vec![published.clone()];
        for ((wait, mail), identities) in waits
            .iter()
            .zip(identities[1..identities.len() - 1].as_chunks::<2>().0)
        {
            let matched = wait_matched_event(&identities[0], wait, mail, 0);
            let matched = append_runtime_event(&transaction, matched)?.event;
            let continuation = wait_continuation_event(&identities[1], wait, &matched);
            let continuation = append_runtime_event(&transaction, continuation)?.event;
            events.extend([matched, continuation]);
        }
        let terminal = deferred_publication_published_event(
            &identities[identities.len() - 1],
            &publication,
            &published,
        );
        events.push(append_runtime_event(&transaction, terminal)?.event);
        transaction
            .commit()
            .map_err(|database| database_error("commit deferred publication", database))?;
        Ok(Some(events))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DueKind {
    Wait,
    Publication,
}

impl DueKind {
    fn next(wait: Option<&Wait>, publication: Option<&DeferredPublication>) -> Option<Self> {
        match (wait, publication) {
            (None, None) => None,
            (Some(_wait), None) => Some(Self::Wait),
            (None, Some(_publication)) => Some(Self::Publication),
            (Some(wait), Some(publication)) => {
                if wait.deadline_ms().unwrap_or(i64::MAX) <= publication.publish_at_ms() {
                    Some(Self::Wait)
                } else {
                    Some(Self::Publication)
                }
            }
        }
    }
}

fn next_future_wait_deadline(
    connection: &Connection,
    now_ms: i64,
) -> Result<Option<i64>, DispatchError> {
    connection
        .query_row(
            "SELECT MIN(deadline_ms) FROM waits
             WHERE status = 'active' AND deadline_ms > ?1",
            params![now_ms],
            |row| row.get(0),
        )
        .map_err(|database| database_error("read next wait deadline", database))
}

fn next_future_publication_deadline(
    connection: &Connection,
    now_ms: i64,
) -> Result<Option<i64>, DispatchError> {
    connection
        .query_row(
            "SELECT MIN(publish_at_ms) FROM deferred_publications
             WHERE status = 'pending' AND publish_at_ms > ?1",
            params![now_ms],
            |row| row.get(0),
        )
        .map_err(|database| database_error("read next publication deadline", database))
}

fn next_future_claim_deadline(
    connection: &Connection,
    now_ms: i64,
) -> Result<Option<i64>, DispatchError> {
    connection
        .query_row(
            "SELECT MIN(claimed_until) FROM queue_claims WHERE claimed_until > ?1",
            params![now_ms],
            |row| row.get(0),
        )
        .map_err(|database| database_error("read next claim deadline", database))
}

fn next_future_queue_deadline(
    connection: &Connection,
    now_ms: i64,
) -> Result<Option<i64>, DispatchError> {
    connection
        .query_row(
            "SELECT MIN(available_at) FROM queue_items
             WHERE status = 'available' AND available_at > ?1",
            params![now_ms],
            |row| row.get(0),
        )
        .map_err(|database| database_error("read next queue deadline", database))
}

/// Whether `arm` of `wait` accepts `event`: the event has the arm's type,
/// every authored field and every `where` predicate, and the arm hears it.
/// The arm listens from the wait's position unless it names its own.
fn arm_accepts(wait: &Wait, arm: &WaitArm, event: &Event) -> bool {
    // The mailbox arm names no event type of its own; the session's watches
    // say what it holds.
    if arm.is_mailbox() || event.event_type != arm.event_type {
        return false;
    }
    listener_of(wait, arm.from_cursor.unwrap_or(wait.from_cursor)).hears(event)
        && arm
            .fields
            .iter()
            .all(|(key, value)| event.payload.get(key) == Some(value))
        && crate::routing::payload_matches_where(&event.payload, &arm.filter)
}

/// `wait` as a listener from `from`.
fn listener_of(wait: &Wait, from: u64) -> Listener<'_> {
    Listener {
        from,
        created: wait.created_cursor,
        run: wait.source_run_id.as_deref(),
        session: wait.session_id.as_str(),
    }
}

/// The earliest position an arm of `wait` listens from.
fn earliest_from(wait: &Wait) -> u64 {
    wait.arms
        .iter()
        .filter_map(|arm| arm.from_cursor)
        .fold(wait.from_cursor, u64::min)
}

/// The arms of `wait` that `event` satisfies, by position.
fn arms_accepting(wait: &Wait, event: &Event) -> Vec<usize> {
    wait.arms
        .iter()
        .enumerate()
        .filter(|(_index, arm)| arm_accepts(wait, arm, event))
        .map(|(index, _arm)| index)
        .collect()
}

/// Whether `mail` is enough to resume the session: one event for a wait on
/// any arm, an event for each arm for a wait on all of them.
fn wait_is_satisfied(wait: &Wait, mail: &[Mail]) -> bool {
    match wait.mode {
        WaitMode::Any => !mail.is_empty(),
        WaitMode::All => (0..wait.arms.len())
            .all(|index| mail.iter().any(|message| message.arms.contains(&index))),
    }
}

/// The active waits `event` resumes, each with the mail it resumes on.
///
/// An event resumes a wait when it satisfies one of its arms and, with what
/// the journal already holds for the others, the wait is satisfied.
fn matching_waits(
    connection: &Connection,
    event: &Event,
) -> Result<Vec<(Wait, Vec<Mail>)>, DispatchError> {
    let mut matching = Vec::new();
    for wait in active_waits(connection)? {
        let mut arms = arms_accepting(&wait, event);
        if let Some(mailbox) = wait.arms.iter().position(WaitArm::is_mailbox)
            && active_watches(connection, &wait.session_id)?
                .iter()
                .any(|watch| watch_accepts(watch, event))
        {
            arms.push(mailbox);
            arms.sort_unstable();
        }
        if arms.is_empty() {
            continue;
        }
        let mut mail = mail_for_wait(connection, &wait, earliest_from(&wait), 0, u64::MAX)?;
        if event.cursor.is_none() {
            mail.push(Mail {
                event: event.clone(),
                arms,
            });
        }
        if wait_is_satisfied(&wait, &mail) {
            mail.truncate(MAIL_PER_WAIT);
            matching.push((wait, mail));
        }
    }
    Ok(matching)
}

fn active_waits(connection: &Connection) -> Result<Vec<Wait>, DispatchError> {
    let sql = format!(
        "SELECT {WAIT_COLUMNS}
         FROM waits AS wait
         WHERE wait.status = 'active'
         ORDER BY wait.created_cursor ASC, wait.handle ASC"
    );
    let mut statement = connection
        .prepare(&sql)
        .map_err(|database| database_error("prepare active wait read", database))?;
    let rows = statement
        .query_map([], StoredWait::from_row)
        .map_err(|database| database_error("read active waits", database))?;
    let mut waits = Vec::new();
    for row in rows {
        let stored = row.map_err(|database| database_error("read active wait", database))?;
        waits.push(stored.into_model()?);
    }
    Ok(waits)
}

/// The position of the newest journal entry, or zero for an empty journal.
fn journal_head_cursor(connection: &Connection) -> Result<u64, DispatchError> {
    let head: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(cursor), 0) FROM journal_entries",
            [],
            |row| row.get(0),
        )
        .map_err(|database| database_error("read journal head", database))?;
    u64::try_from(head).map_err(|_error| DispatchError::CorruptJournal {
        cursor: None,
        field: "cursor",
    })
}

/// The types of the events journaled after `after`.
fn event_types_after(
    connection: &Connection,
    after: u64,
) -> Result<BTreeSet<String>, DispatchError> {
    let after = i64::try_from(after).unwrap_or(i64::MAX);
    let mut statement = connection
        .prepare("SELECT DISTINCT event_type FROM journal_entries WHERE cursor > ?1")
        .map_err(|database| database_error("prepare arrived event types", database))?;
    let rows = statement
        .query_map(params![after], |row| row.get::<_, String>(0))
        .map_err(|database| database_error("read arrived event types", database))?;
    let mut types = BTreeSet::new();
    for row in rows {
        types.insert(row.map_err(|database| database_error("read arrived event type", database))?);
    }
    Ok(types)
}

/// The events after `after` and up to `until` that satisfy an arm of
/// `wait`, oldest first. The mailbox arm reads each watch from where it
/// listens, or from `mail_after` when the wait was already read that far.
fn mail_for_wait(
    connection: &Connection,
    wait: &Wait,
    after: u64,
    mail_after: u64,
    until: u64,
) -> Result<Vec<Mail>, DispatchError> {
    let types: BTreeSet<&str> = wait
        .arms
        .iter()
        .filter(|arm| !arm.is_mailbox())
        .map(|arm| arm.event_type.as_str())
        .collect();
    let mut mail = Vec::new();
    for event_type in types {
        let entries = load_entries_matching(
            connection,
            &EventFilter {
                event_type: Some(event_type.to_owned()),
                after_cursor: Some(after),
                ..EventFilter::default()
            },
        )?;
        for entry in entries {
            if entry.event.cursor.is_some_and(|cursor| cursor > until) {
                continue;
            }
            let arms = arms_accepting(wait, &entry.event);
            if !arms.is_empty() {
                mail.push(Mail {
                    event: entry.event,
                    arms,
                });
            }
        }
    }
    // The mailbox arm holds whatever the session's watches hold, from where
    // each watch listens: it does not start over with the wait.
    if let Some(mailbox) = wait.arms.iter().position(WaitArm::is_mailbox) {
        let watches = active_watches(connection, &wait.session_id)?;
        let (held, _more) = mail_of_watches(
            connection,
            &wait.session_id,
            &watches,
            mail_after,
            usize::MAX,
        )?;
        let held = held
            .into_iter()
            .filter(|message| message.event.cursor.is_none_or(|cursor| cursor <= until))
            // The watches say what is mail; the wait adds that its own turn
            // does not answer it with what it wrote before waiting.
            .filter(|message| listener_of(wait, 0).hears(&message.event))
            .map(|message| Mail {
                event: message.event,
                arms: vec![mailbox],
            })
            .collect();
        merge_mail(&mut mail, held);
    }
    mail.sort_by_key(|message| message.event.cursor);
    Ok(mail)
}

/// Whether the active wait of `session_id` takes `event`: one of its arms
/// accepts it. Routing leaves such a session out, so the event reaches it
/// once, when the wait is satisfied.
pub(super) fn wait_takes(
    connection: &Connection,
    session_id: &SessionId,
    event: &Event,
) -> Result<bool, DispatchError> {
    let Some(wait) = active_wait_for_session(connection, session_id)? else {
        return Ok(false);
    };
    if !arms_accepting(&wait, event).is_empty() {
        return Ok(true);
    }
    Ok(wait.arms.iter().any(WaitArm::is_mailbox)
        && active_watches(connection, session_id)?
            .iter()
            .any(|watch| watch_accepts(watch, event)))
}

/// The position below which every ingress event has been routed. Mail is
/// delivered up to here only: routing decides first whether a session gets
/// an event as a turn or as the match of its wait.
fn routed_head(connection: &Connection, head: u64) -> Result<u64, DispatchError> {
    let earliest: Option<i64> = connection
        .query_row(
            "SELECT MIN(input_cursor) FROM queue_items
             WHERE status = 'pending' AND target_agent = ''",
            [],
            |row| row.get(0),
        )
        .map_err(|database| database_error("read earliest unrouted event", database))?;
    Ok(
        match earliest.and_then(|cursor| u64::try_from(cursor).ok()) {
            Some(unrouted) => head.min(unrouted.saturating_sub(1)),
            None => head,
        },
    )
}

/// Adds `more` to `mail`. An event already there keeps one entry and gains
/// the arms it also satisfies.
fn merge_mail(mail: &mut Vec<Mail>, more: Vec<Mail>) {
    for message in more {
        match mail
            .iter_mut()
            .find(|known| known.event.id == message.event.id)
        {
            Some(known) => {
                for arm in message.arms {
                    if !known.arms.contains(&arm) {
                        known.arms.push(arm);
                    }
                }
                known.arms.sort_unstable();
            }
            None => mail.push(message),
        }
    }
}

pub(super) fn active_wait_for_session(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<Wait>, DispatchError> {
    let sql = format!(
        "SELECT {WAIT_COLUMNS}
         FROM waits AS wait
         WHERE wait.session_id = ?1 AND wait.status = 'active'"
    );
    let stored = connection
        .query_row(&sql, params![session_id.as_str()], StoredWait::from_row)
        .optional()
        .map_err(|database| database_error("read active session wait", database))?;
    stored.map(StoredWait::into_model).transpose()
}

pub(super) fn resource_kind_for_handle(handle: &str) -> Result<ResourceKind, DispatchError> {
    if handle.starts_with("wait_") {
        return Ok(ResourceKind::Wait);
    }
    if handle.starts_with("pub_") {
        return Ok(ResourceKind::DeferredPublication);
    }
    Err(DispatchError::InvalidCancellationHandle {
        handle: handle.to_owned(),
    })
}

pub(super) fn cancel_resource_in_transaction(
    transaction: &Transaction<'_>,
    handle: &str,
    reason: Option<&str>,
    source_agent_id: Option<&str>,
    source_session_id: Option<&str>,
    identity: &RuntimeEventIdentity,
    resource_kind: ResourceKind,
) -> Result<ResourceCancellationOutcome, DispatchError> {
    match resource_kind {
        ResourceKind::Wait => {
            let Some(wait) = load_wait(transaction, handle)? else {
                return Err(DispatchError::CancellationResourceNotFound {
                    handle: handle.to_owned(),
                });
            };
            authorize_resource_cancellation(
                handle,
                &wait.agent_id,
                Some(wait.session_id.as_str()),
                source_agent_id,
                source_session_id,
            )?;
            match wait.status {
                WaitStatus::Active => {
                    let event = wait_cancelled_event(
                        identity,
                        &wait,
                        reason,
                        source_agent_id,
                        source_session_id,
                    );
                    let event = append_runtime_event(transaction, event)?;
                    if !event.inserted {
                        return Err(corrupt_projection("waits", "status"));
                    }
                    Ok(ResourceCancellationOutcome {
                        handle: handle.to_owned(),
                        resource_kind,
                        status: ResourceCancellationStatus::Cancelled,
                        changed: true,
                        event: Some(event.event),
                    })
                }
                WaitStatus::Matched => Ok(terminal_resource_cancellation(
                    handle,
                    resource_kind,
                    ResourceCancellationStatus::Matched,
                )),
                WaitStatus::TimedOut => Ok(terminal_resource_cancellation(
                    handle,
                    resource_kind,
                    ResourceCancellationStatus::TimedOut,
                )),
                WaitStatus::Cancelled => Ok(terminal_resource_cancellation(
                    handle,
                    resource_kind,
                    ResourceCancellationStatus::Cancelled,
                )),
            }
        }
        ResourceKind::DeferredPublication => {
            let Some(publication) = load_deferred_publication(transaction, handle)? else {
                return Err(DispatchError::CancellationResourceNotFound {
                    handle: handle.to_owned(),
                });
            };
            authorize_resource_cancellation(
                handle,
                &publication.source_agent_id,
                publication
                    .source_session_id
                    .as_ref()
                    .map(SessionId::as_str),
                source_agent_id,
                source_session_id,
            )?;
            match publication.status {
                DeferredPublicationStatus::Pending => {
                    let event = deferred_publication_cancelled_event(
                        identity,
                        &publication,
                        reason,
                        source_agent_id,
                        source_session_id,
                    );
                    let event = append_runtime_event(transaction, event)?;
                    if !event.inserted {
                        return Err(corrupt_projection("deferred_publications", "status"));
                    }
                    Ok(ResourceCancellationOutcome {
                        handle: handle.to_owned(),
                        resource_kind,
                        status: ResourceCancellationStatus::Cancelled,
                        changed: true,
                        event: Some(event.event),
                    })
                }
                DeferredPublicationStatus::Published => Ok(terminal_resource_cancellation(
                    handle,
                    resource_kind,
                    ResourceCancellationStatus::Published,
                )),
                DeferredPublicationStatus::Cancelled => Ok(terminal_resource_cancellation(
                    handle,
                    resource_kind,
                    ResourceCancellationStatus::Cancelled,
                )),
                DeferredPublicationStatus::Claimed => {
                    Err(corrupt_projection("deferred_publications", "status"))
                }
            }
        }
    }
}

fn authorize_resource_cancellation(
    handle: &str,
    creator_agent_id: &str,
    creator_session_id: Option<&str>,
    source_agent_id: Option<&str>,
    source_session_id: Option<&str>,
) -> Result<(), DispatchError> {
    let agent_mismatch = source_agent_id.is_some_and(|source| source != creator_agent_id);
    let session_mismatch =
        source_session_id.is_some_and(|source| Some(source) != creator_session_id);
    if agent_mismatch || session_mismatch {
        return Err(DispatchError::CancellationAuthorityMismatch {
            handle: handle.to_owned(),
        });
    }
    Ok(())
}

fn terminal_resource_cancellation(
    handle: &str,
    resource_kind: ResourceKind,
    status: ResourceCancellationStatus,
) -> ResourceCancellationOutcome {
    ResourceCancellationOutcome {
        handle: handle.to_owned(),
        resource_kind,
        status,
        changed: false,
        event: None,
    }
}

fn next_due_wait(connection: &Connection, now_ms: i64) -> Result<Option<Wait>, DispatchError> {
    let sql = format!(
        "SELECT {WAIT_COLUMNS}
         FROM waits AS wait
         JOIN journal_entries AS created
           ON created.event_id = wait.created_event_id
         WHERE wait.status = 'active'
           AND wait.deadline_ms IS NOT NULL
           AND wait.deadline_ms <= ?1
         ORDER BY wait.deadline_ms ASC, created.cursor ASC, wait.handle ASC
         LIMIT 1"
    );
    let stored = connection
        .query_row(&sql, params![now_ms], StoredWait::from_row)
        .optional()
        .map_err(|database| database_error("read next due wait", database))?;
    stored.map(StoredWait::into_model).transpose()
}

fn next_due_deferred_publication(
    connection: &Connection,
    now_ms: i64,
) -> Result<Option<DeferredPublication>, DispatchError> {
    let sql = format!(
        "SELECT {DEFERRED_PUBLICATION_COLUMNS}
         FROM deferred_publications AS publication
         JOIN journal_entries AS created
           ON created.event_id = publication.created_event_id
         WHERE publication.status = 'pending' AND publication.publish_at_ms <= ?1
         ORDER BY publication.publish_at_ms ASC, created.cursor ASC,
                  publication.handle ASC
         LIMIT 1"
    );
    let stored = connection
        .query_row(&sql, params![now_ms], StoredDeferredPublication::from_row)
        .optional()
        .map_err(|database| database_error("read next due deferred publication", database))?;
    stored
        .map(StoredDeferredPublication::into_model)
        .transpose()
}
