//! Walks transcript event lineages by their stored parent links and checks
//! them against the rebuildable event index.
//!
//! Every event object carries its parent's object id, so a lineage never
//! depends on the index. The index maps a reserved event counter back to the
//! object, which is what a transcript needs when it names a parent by id.

use std::collections::{BTreeMap, BTreeSet};

use crate::runtime::journal::{ProjectionFact, SessionProjection};
use crate::store::content::{ContentStore, ObjectId, StoreTransaction};
use crate::transcript::output::RecordedOutput;
use crate::transcript::{SessionError, SessionInput, TranscriptEntry, TranscriptEventId};

use super::codec::{
    get_typed, get_typed_from_transaction, get_typed_with_links, get_unlinked_typed,
    get_unlinked_values, session_store_error, verify_object_links,
};
use super::events::{get_journal_events, get_persisted_projection_facts};
use super::schema::{
    EVENT, EventManifest, REPL_OUTPUT, ROOT, ROOT_MANIFEST_VERSION, SESSION_INPUT,
    SessionNamespace, SessionRootManifest,
};

pub(super) fn load_root(
    store: &ContentStore,
    root: String,
    namespace: &SessionNamespace,
) -> Result<ObjectId, SessionError> {
    let root = root.parse().map_err(session_store_error)?;
    let manifest = get_unlinked_typed::<SessionRootManifest>(store, &root, ROOT)?;
    let SessionRootManifest {
        version,
        workspace_root,
    } = manifest;
    if version != ROOT_MANIFEST_VERSION {
        return Err(SessionError::version(format!(
            "unsupported session workspace version {version}; expected {ROOT_MANIFEST_VERSION}"
        )));
    }
    if workspace_root != namespace.workspace_root {
        return Err(SessionError::corrupt(
            "session workspace root does not match its namespace",
        ));
    }
    Ok(root)
}

pub(super) fn get_event_manifest(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<EventManifest, SessionError> {
    get_typed(store, id, EVENT)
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
            return Err(SessionError::corrupt(
                "session event lineage contains a cycle",
            ));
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
                return Err(SessionError::corrupt(
                    "session event lineage contains a cycle",
                ));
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
    let mut projection = SessionProjection::empty();
    let mut expected_turn = 1_u64;
    let mut next_step = 1_usize;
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
                return Err(SessionError::corrupt(
                    "session transcript turn does not follow its parent",
                ));
            }
            expected_turn = expected_turn
                .checked_add(1)
                .ok_or_else(|| SessionError::invalid("session transcript turn overflow"))?;
        }
        let events = get_journal_events(store, &manifest.journal)?;
        drop(events);
        let facts = get_persisted_projection_facts(store, &manifest.journal)?;
        next_step = verify_journal_steps(manifest.turn, &facts, next_step)?;
        apply_facts(&mut projection, &facts, "invalid session replay")?;
    }
    Ok(())
}

/// Checks that model steps form one unbroken sequence across the lineage.
///
/// A numbered turn may hold any number of steps, including none for a turn
/// that only ran a user command, but unnumbered entries such as `/diff` or
/// recovery never start a step. Returns the step the next entry must start.
fn verify_journal_steps(
    turn: Option<u64>,
    facts: &[ProjectionFact],
    mut next_step: usize,
) -> Result<usize, SessionError> {
    for fact in facts {
        let ProjectionFact::StepStarted(step) = fact else {
            continue;
        };
        if turn.is_none() {
            return Err(SessionError::corrupt(
                "an unnumbered transcript entry started a model step",
            ));
        }
        if *step != next_step {
            return Err(SessionError::corrupt(format!(
                "model step {step} does not follow step {}",
                next_step.saturating_sub(1)
            )));
        }
        next_step = next_step
            .checked_add(1)
            .ok_or_else(|| SessionError::invalid("model step overflow"))?;
    }
    Ok(next_step)
}

fn apply_facts(
    projection: &mut SessionProjection,
    facts: &[ProjectionFact],
    failure: &str,
) -> Result<(), SessionError> {
    for fact in facts {
        projection
            .apply_fact(fact)
            .map_err(|error| SessionError::corrupt(format!("{failure}: {error}")))?;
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
    let mut projection = SessionProjection::empty();
    let mut cursor = 0_usize;
    for ids in &lineage {
        let facts = get_persisted_projection_facts(store, ids)?;
        cursor = cursor
            .checked_add(facts.len())
            .ok_or_else(|| SessionError::invalid("session journal cursor overflow"))?;
        apply_facts(&mut projection, &facts, "invalid session replay")?;
    }
    if cursor != base_cursor {
        return Err(SessionError::corrupt(
            "runtime checkpoint cursor does not match its base lineage",
        ));
    }
    let events = get_journal_events(store, journal)?;
    drop(events);
    let facts = get_persisted_projection_facts(store, journal)?;
    apply_facts(&mut projection, &facts, "invalid runtime checkpoint")
}

/// Resolves a pending event's parent to its object id.
///
/// Parents already persisted are looked up through the index and checked
/// against the manifest they point at; parents pending in the same write are
/// taken from the objects just put.
pub(super) fn parent_object_id(
    transaction: &StoreTransaction<'_>,
    index: &str,
    parent: Option<TranscriptEventId>,
    persisted: usize,
    pending: &[ObjectId],
    root: &ObjectId,
) -> Result<ObjectId, SessionError> {
    let Some(parent) = parent else {
        return Ok(root.clone());
    };
    let position = usize::try_from(parent.0)
        .ok()
        .and_then(|value| value.checked_sub(1));
    let Some(position) = position else {
        return Err(SessionError::corrupt(
            "session parent identifier is invalid",
        ));
    };
    if position >= persisted {
        let Some(id) = pending.get(position.saturating_sub(persisted)) else {
            return Err(SessionError::corrupt("session parent object is missing"));
        };
        return Ok(id.clone());
    }
    let id = transaction
        .index_object_at(index, position)
        .map_err(session_store_error)?;
    let Some(id) = id else {
        return Err(SessionError::corrupt("session parent object is missing"));
    };
    let manifest = get_typed_from_transaction::<EventManifest>(transaction, &id, EVENT)?;
    if manifest.id != parent {
        return Err(SessionError::corrupt(format!(
            "session event {} occupies the index position for event {}",
            manifest.id.0, parent.0
        )));
    }
    Ok(id)
}

pub(super) fn indexed_event_id(
    store: &ContentStore,
    index: &str,
    target: &ObjectId,
) -> Result<TranscriptEventId, SessionError> {
    let manifest = get_event_manifest(store, target)?;
    validate_indexed_event(store, index, target, &manifest)
}

pub(super) fn indexed_event_object(
    store: &ContentStore,
    index: &str,
    event: TranscriptEventId,
) -> Result<ObjectId, SessionError> {
    let position = event_position(event)?;
    let id = store
        .index_object_at(index, position)
        .map_err(session_store_error)?;
    let Some(id) = id else {
        return Err(SessionError::corrupt(format!(
            "session event {} is not persisted",
            event.0
        )));
    };
    let manifest = get_event_manifest(store, &id)?;
    let stored_event = validate_indexed_event(store, index, &id, &manifest)?;
    if stored_event != event {
        return Err(SessionError::corrupt(format!(
            "session event {} occupies the index position for event {}",
            stored_event.0, event.0
        )));
    }
    Ok(id)
}

fn validate_indexed_event(
    store: &ContentStore,
    index: &str,
    target: &ObjectId,
    manifest: &EventManifest,
) -> Result<TranscriptEventId, SessionError> {
    let position = event_position(manifest.id)?;
    let indexed = store
        .index_object_at(index, position)
        .map_err(session_store_error)?;
    if indexed.as_ref() != Some(target) {
        return Err(SessionError::corrupt(format!(
            "session event {} is not indexed at its declared position",
            manifest.id.0
        )));
    }
    Ok(manifest.id)
}

fn indexed_parent_event_id(
    store: &ContentStore,
    index: &str,
    target: &ObjectId,
    child: TranscriptEventId,
) -> Result<TranscriptEventId, SessionError> {
    let parent = indexed_event_id(store, index, target)?;
    if parent.0 >= child.0 {
        return Err(SessionError::corrupt(
            "session event parent is not an ancestor",
        ));
    }
    Ok(parent)
}

pub(super) fn event_position(event: TranscriptEventId) -> Result<usize, SessionError> {
    let position = usize::try_from(event.0)
        .ok()
        .and_then(|position| position.checked_sub(1));
    let Some(position) = position else {
        return Err(SessionError::corrupt("session event identifier is invalid"));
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
    let input = get_unlinked_typed::<SessionInput>(store, input, SESSION_INPUT)?;
    let output = get_unlinked_values::<RecordedOutput>(store, output, REPL_OUTPUT)?;
    Ok(TranscriptEntry {
        id,
        parent,
        turn: *turn,
        input,
        output,
        agent_events: Vec::new(),
    })
}

pub(super) fn load_event_preview_input(
    store: &ContentStore,
    head: &ObjectId,
) -> Result<SessionInput, SessionError> {
    let event = get_event_manifest(store, head)?;
    get_typed::<SessionInput>(store, &event.input, SESSION_INPUT)
}

/// Verifies every index row against the manifest it names.
pub(super) fn verify_event_index(
    store: &ContentStore,
    index: &str,
    event_high_water: usize,
) -> Result<(), SessionError> {
    let mut after = None;
    loop {
        let entries = store
            .index_entries_after(index, after, 256)
            .map_err(session_store_error)?;
        let Some((last, _id)) = entries.last() else {
            return Ok(());
        };
        after = Some(*last);
        for (position, object_id) in &entries {
            let (manifest, links) = get_typed_with_links::<EventManifest>(store, object_id, EVENT)?;
            verify_object_links(object_id, &links, &manifest.links())?;
            let expected = event_position(manifest.id)?;
            if expected != *position {
                return Err(SessionError::corrupt(format!(
                    "session event {} is indexed at position {position}, expected {expected}",
                    manifest.id.0
                )));
            }
            if *position >= event_high_water {
                return Err(SessionError::corrupt(format!(
                    "session event {} exceeds the workspace event high-water {event_high_water}",
                    manifest.id.0
                )));
            }
        }
    }
}

/// Collects the index entries reachable from the branch heads by following
/// stored parent links, which is the set a rebuild or prune keeps.
pub(super) fn reachable_event_index(
    store: &ContentStore,
    heads: &BTreeMap<String, ObjectId>,
    root: &ObjectId,
    event_high_water: usize,
) -> Result<Vec<(usize, ObjectId)>, SessionError> {
    let mut events = BTreeMap::new();
    let mut pending = Vec::new();
    for head in heads.values() {
        if head != root {
            pending.push(head.clone());
        }
    }
    while let Some(id) = pending.pop() {
        if events.contains_key(&id) {
            continue;
        }
        let manifest = get_event_manifest(store, &id)?;
        let position = event_position(manifest.id)?;
        if position >= event_high_water {
            return Err(SessionError::corrupt(format!(
                "session event {} exceeds the workspace event high-water {event_high_water}",
                manifest.id.0
            )));
        }
        if let Some(parent) = &manifest.parent
            && parent != root
        {
            pending.push(parent.clone());
        }
        events.insert(id, manifest);
    }
    let mut indexed = BTreeMap::new();
    for (object_id, manifest) in &events {
        if let Some(previous) = indexed.insert(manifest.id, object_id.clone()) {
            return Err(SessionError::corrupt(format!(
                "session events {previous} and {object_id} declare the same identifier {}",
                manifest.id.0
            )));
        }
        let Some(parent) = &manifest.parent else {
            continue;
        };
        if parent == root {
            continue;
        }
        let Some(parent_manifest) = events.get(parent) else {
            return Err(SessionError::corrupt(format!(
                "session event {} references an unknown parent {parent}",
                manifest.id.0
            )));
        };
        if parent_manifest.id.0 >= manifest.id.0 {
            return Err(SessionError::corrupt(
                "session event parent is not an ancestor",
            ));
        }
    }
    let mut entries = Vec::new();
    for (id, object_id) in indexed {
        entries.push((event_position(id)?, object_id));
    }
    Ok(entries)
}
