//! Workspace-level operations over a shared store: listing, inspecting,
//! verifying, rebuilding, renaming, deleting, and pruning sessions.
//!
//! Read paths open the file read-only so they never create tables in a store
//! they then reject; every read path takes one snapshot so it observes a
//! single WAL state.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::store::content::{ContentStore, ObjectId, StoreTransaction};
use crate::transcript::{SessionError, SessionInput, TranscriptEntry, TranscriptEventId};

use super::codec::{get_typed_with_links, get_unlinked_typed, put_typed, session_store_error};
use super::lease::active_branch_setting;
use super::lineage::{
    indexed_event_id, load_event_preview_input, load_root, reachable_event_index,
    verify_event_index, verify_event_lineages, verify_runtime_checkpoint_replay,
};
use super::schema::{
    FORMAT_SETTING, FORMAT_USER_VERSION, FORMAT_VERSION, METADATA, ROOT, ROOT_MANIFEST_VERSION,
    ROOT_SETTING_SUFFIX, RUNTIME_CHECKPOINT, RuntimeCheckpointManifest, SessionMetadata,
    SessionNamespace, SessionRootManifest, SessionWriterLeaseManifest, WRITER_LEASE,
};
#[cfg(feature = "terminal")]
use super::{ContentSessionStore, SessionLoad, SessionSelection, SessionSnapshot};
use super::{
    SessionDeletion, SessionSummary, StoreAccess, StorePruneReport, StoreRebuildReport,
    StoreVerificationReport, load_event_high_water,
};

pub(super) struct SessionMetadataCatalog {
    pub(super) entries: BTreeMap<String, SessionMetadata>,
    pub(super) heads: BTreeMap<String, ObjectId>,
}

/// Lists the sessions recorded for one workspace, most recently updated first.
pub fn list_sessions(
    path: &Path,
    workspace_root: &Path,
) -> Result<Vec<SessionSummary>, SessionError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let store = ContentStore::open_read_only(path).map_err(session_store_error)?;
    validate_store_version(&store, path)?;
    if !store.has_schema().map_err(session_store_error)? {
        return Ok(Vec::new());
    }
    let namespace = SessionNamespace::new(workspace_root);
    let snapshot = store.snapshot().map_err(session_store_error)?;
    let root = snapshot
        .setting(&namespace.root_setting)
        .map_err(session_store_error)?;
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    let root = load_root(&snapshot, root, &namespace)?;
    let heads = load_heads(&snapshot, &namespace)?;
    let metadata = load_metadata(&snapshot, &namespace)?.entries;
    build_session_summaries(&snapshot, &namespace, &root, &heads, &metadata)
}

#[cfg(feature = "terminal")]
pub(crate) fn inspect_session(
    path: &Path,
    workspace_root: &Path,
    session: &str,
) -> Result<SessionSnapshot, SessionError> {
    if !path.exists() {
        return Err(SessionError::not_found(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let (store, log) = ContentSessionStore::open_with(
        path,
        workspace_root,
        SessionLoad::Lineage,
        SessionSelection::Named(session),
        StoreAccess::ReadOnly,
    )?;
    let summaries = store.summaries(&log)?;
    let mut selected = None;
    for summary in summaries {
        if summary.id == session {
            selected = Some(summary);
            break;
        }
    }
    let Some(summary) = selected else {
        return Err(SessionError::not_found(format!(
            "session {session} does not exist in this workspace"
        )));
    };
    let checkpoints = store.checkpoints(session)?;
    Ok(SessionSnapshot {
        summary,
        log,
        checkpoints,
        store,
    })
}

/// Opens the store for the requested access, validating the format on a
/// read-only probe first so a rejected file is never modified.
pub(super) fn open_store(path: &Path, access: StoreAccess) -> Result<ContentStore, SessionError> {
    if path.exists() {
        let probe = ContentStore::open_read_only(path).map_err(session_store_error)?;
        validate_store_version(&probe, path)?;
        if let StoreAccess::ReadOnly = access {
            return Ok(probe);
        }
        drop(probe);
    } else if let StoreAccess::ReadOnly = access {
        return Err(SessionError::not_found(format!(
            "session store {} does not exist",
            path.display()
        )));
    }
    ContentStore::open(path).map_err(session_store_error)
}

fn open_existing(path: &Path, access: StoreAccess) -> Result<ContentStore, SessionError> {
    if !path.exists() {
        return Err(SessionError::not_found(format!(
            "session store {} does not exist",
            path.display()
        )));
    }
    open_store(path, access)
}

/// Loads every workspace root recorded in the store, checking each against
/// the setting that names it.
fn load_workspaces(store: &ContentStore) -> Result<Vec<PathBuf>, SessionError> {
    let roots = store
        .settings(ROOT_SETTING_SUFFIX)
        .map_err(session_store_error)?;
    let mut workspaces = Vec::new();
    for (setting, root) in &roots {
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
        let namespace = SessionNamespace::new(&workspace_root);
        if namespace.root_setting != setting.as_str() {
            return Err(SessionError::corrupt(format!(
                "workspace root setting {setting} does not match its stored path"
            )));
        }
        workspaces.push(workspace_root);
    }
    Ok(workspaces)
}

/// Checks every hash, link, derivation, index, and session projection in a store.
pub fn verify_store(path: &Path) -> Result<StoreVerificationReport, SessionError> {
    let store = open_existing(path, StoreAccess::ReadOnly)?;
    let snapshot = store.snapshot().map_err(session_store_error)?;
    let content = snapshot.verify().map_err(session_store_error)?;
    let workspaces = load_workspaces(&snapshot)?;
    let mut sessions = 0_usize;
    for workspace in &workspaces {
        let namespace = SessionNamespace::new(workspace);
        sessions = sessions.saturating_add(verify_workspace(&snapshot, &namespace)?);
    }
    Ok(StoreVerificationReport {
        objects: content.objects,
        derivations: content.derivations,
        refs: content.refs,
        index_entries: content.index_entries,
        workspaces: workspaces.len(),
        sessions,
    })
}

fn verify_workspace(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<usize, SessionError> {
    let root = store
        .setting(&namespace.root_setting)
        .map_err(session_store_error)?;
    let Some(root) = root else {
        return Err(SessionError::corrupt("session workspace root is missing"));
    };
    let root = load_root(store, root, namespace)?;
    let event_high_water = load_event_high_water(store, namespace)?;
    verify_event_index(store, &namespace.event_index, event_high_water)?;
    let heads = load_heads(store, namespace)?;
    let active = active_branch_setting(store, namespace)?;
    if !heads.is_empty() && !heads.contains_key(&active) {
        return Err(SessionError::not_found(
            "active session branch does not exist",
        ));
    }
    let metadata = load_metadata(store, namespace)?;
    for session in metadata.entries.keys() {
        if !heads.contains_key(session) {
            return Err(SessionError::corrupt(format!(
                "session metadata exists without branch {session}"
            )));
        }
    }
    let writers = verify_writer_leases(store, namespace, &root, &heads, event_high_water)?;
    verify_runtime_checkpoints(store, namespace, &root, &writers)?;
    verify_event_lineages(store, &namespace.event_index, &heads, &root)?;
    Ok(heads.len())
}

/// Recomputes the disposable event indexes from the canonical session graphs.
pub fn rebuild_store(path: &Path) -> Result<StoreRebuildReport, SessionError> {
    let mut store = open_existing(path, StoreAccess::ReadWrite)?;
    let rebuilt = {
        let snapshot = store.snapshot().map_err(session_store_error)?;
        reachable_indexes(&snapshot)?
    };
    let transaction = store.transaction().map_err(session_store_error)?;
    let mut entries = 0_usize;
    for index in &rebuilt {
        transaction
            .replace_index(&index.namespace, &index.entries)
            .map_err(session_store_error)?;
        entries = entries.saturating_add(index.entries.len());
    }
    transaction.commit().map_err(session_store_error)?;
    Ok(StoreRebuildReport {
        workspaces: rebuilt.len(),
        index_entries: entries,
    })
}

/// Drops everything no branch can reach: index rows for orphaned events,
/// then objects and derivations nothing references, then file slack.
///
/// Roots are refs, workspace root settings, and the surviving index rows;
/// `ContentStore::prune` recomputes them inside its own transaction so a
/// concurrent append cannot lose objects between marking and sweeping.
pub fn prune_store(path: &Path) -> Result<StorePruneReport, SessionError> {
    let mut store = open_existing(path, StoreAccess::ReadWrite)?;
    let rebuilt = {
        let snapshot = store.snapshot().map_err(session_store_error)?;
        reachable_indexes(&snapshot)?
    };
    let transaction = store.transaction().map_err(session_store_error)?;
    let mut before = 0_usize;
    let mut after = 0_usize;
    for index in &rebuilt {
        before = before.saturating_add(
            transaction
                .index_entries(&index.namespace)
                .map_err(session_store_error)?
                .len(),
        );
        transaction
            .replace_index(&index.namespace, &index.entries)
            .map_err(session_store_error)?;
        after = after.saturating_add(index.entries.len());
    }
    transaction.commit().map_err(session_store_error)?;
    let swept = store
        .prune(ROOT_SETTING_SUFFIX)
        .map_err(session_store_error)?;
    Ok(StorePruneReport {
        workspaces: rebuilt.len(),
        index_entries: before.saturating_sub(after),
        objects: swept.objects,
        derivations: swept.derivations,
    })
}

/// The index rows one workspace keeps after following its branch heads.
struct WorkspaceIndex {
    namespace: String,
    entries: Vec<(usize, ObjectId)>,
}

fn reachable_indexes(store: &ContentStore) -> Result<Vec<WorkspaceIndex>, SessionError> {
    let mut rebuilt = Vec::new();
    for workspace in load_workspaces(store)? {
        let namespace = SessionNamespace::new(&workspace);
        let root = store
            .setting(&namespace.root_setting)
            .map_err(session_store_error)?;
        let Some(root) = root else {
            return Err(SessionError::corrupt("session workspace root is missing"));
        };
        let root = load_root(store, root, &namespace)?;
        let event_high_water = load_event_high_water(store, &namespace)?;
        let heads = load_heads(store, &namespace)?;
        let entries = reachable_event_index(store, &heads, &root, event_high_water)?;
        rebuilt.push(WorkspaceIndex {
            namespace: namespace.event_index,
            entries,
        });
    }
    Ok(rebuilt)
}

fn verify_writer_leases(
    store: &ContentStore,
    namespace: &SessionNamespace,
    root: &ObjectId,
    heads: &BTreeMap<String, ObjectId>,
    event_high_water: usize,
) -> Result<BTreeMap<String, SessionWriterLeaseManifest>, SessionError> {
    let writer_refs = store
        .refs(&namespace.writer_prefix)
        .map_err(session_store_error)?;
    let mut writers = BTreeMap::new();
    for (name, object_id) in writer_refs {
        let Some(session) = name.strip_prefix(&namespace.writer_prefix) else {
            return Err(SessionError::corrupt(
                "session writer ref has an invalid namespace",
            ));
        };
        if session.is_empty() || session.contains('/') {
            return Err(SessionError::corrupt(
                "session writer ref has an invalid session",
            ));
        }
        let (lease, links) =
            get_typed_with_links::<SessionWriterLeaseManifest>(store, &object_id, WRITER_LEASE)?;
        if links != [lease.base_head.clone()] {
            return Err(SessionError::corrupt(format!(
                "object {object_id} links disagree with its manifest payload"
            )));
        }
        lease.owner.validate()?;
        verify_writer_lease_state(&lease, session, root, heads)?;
        verify_writer_reservation(store, namespace, &lease, event_high_water)?;
        writers.insert(session.to_owned(), lease);
    }
    Ok(writers)
}

fn verify_writer_lease_state(
    lease: &SessionWriterLeaseManifest,
    session: &str,
    root: &ObjectId,
    heads: &BTreeMap<String, ObjectId>,
) -> Result<(), SessionError> {
    if lease.session != session {
        return Err(SessionError::lease_held(
            "session writer lease ref does not match its manifest",
        ));
    }
    let branch_head = heads.get(session);
    let expected_head = lease.branch_exists.then_some(&lease.base_head);
    if branch_head != expected_head {
        return Err(SessionError::lease_held(
            "session writer lease base head does not match the branch",
        ));
    }
    if !lease.branch_exists && lease.base_head != *root {
        return Err(SessionError::lease_held(
            "branchless session writer lease does not start at the workspace root",
        ));
    }
    Ok(())
}

fn verify_writer_reservation(
    store: &ContentStore,
    namespace: &SessionNamespace,
    lease: &SessionWriterLeaseManifest,
    event_high_water: usize,
) -> Result<(), SessionError> {
    let Some(event) = lease.reserved_event else {
        return Ok(());
    };
    let position = super::lineage::event_position(event)?;
    if position >= event_high_water {
        return Err(SessionError::lease_held(
            "session writer reservation exceeds the workspace event high-water",
        ));
    }
    let occupied = store
        .index_object_at(&namespace.event_index, position)
        .map_err(session_store_error)?;
    if occupied.is_some() {
        return Err(SessionError::lease_held(
            "session writer reservation is already occupied by a persisted event",
        ));
    }
    Ok(())
}

fn verify_runtime_checkpoints(
    store: &ContentStore,
    namespace: &SessionNamespace,
    root: &ObjectId,
    writers: &BTreeMap<String, SessionWriterLeaseManifest>,
) -> Result<(), SessionError> {
    let checkpoint_refs = store
        .refs(&namespace.checkpoint_prefix)
        .map_err(session_store_error)?;
    let mut checkpoint_sessions = BTreeSet::new();
    for (name, object_id) in checkpoint_refs {
        let Some(suffix) = name.strip_prefix(&namespace.checkpoint_prefix) else {
            return Err(SessionError::corrupt(
                "runtime checkpoint ref has an invalid namespace",
            ));
        };
        let mut components = suffix.split('/');
        let (Some(session), Some(owner), Some("active"), None) = (
            components.next(),
            components.next(),
            components.next(),
            components.next(),
        ) else {
            return Err(SessionError::corrupt("runtime checkpoint ref is malformed"));
        };
        let Some(lease) = writers.get(session) else {
            return Err(SessionError::lease_held(
                "runtime checkpoint exists without a session writer lease",
            ));
        };
        if owner != lease.owner.as_str() {
            return Err(SessionError::lease_held(
                "runtime checkpoint owner does not match the session writer lease",
            ));
        }
        if !checkpoint_sessions.insert(session.to_owned()) {
            return Err(SessionError::corrupt(
                "multiple runtime checkpoints require manual repair",
            ));
        }
        verify_runtime_checkpoint(store, namespace, root, lease, &object_id)?;
    }
    Ok(())
}

fn verify_runtime_checkpoint(
    store: &ContentStore,
    namespace: &SessionNamespace,
    root: &ObjectId,
    lease: &SessionWriterLeaseManifest,
    object_id: &ObjectId,
) -> Result<(), SessionError> {
    let (checkpoint, links) =
        get_typed_with_links::<RuntimeCheckpointManifest>(store, object_id, RUNTIME_CHECKPOINT)?;
    checkpoint.owner.validate()?;
    if checkpoint.owner != lease.owner || checkpoint.branch_head != lease.base_head {
        return Err(SessionError::lease_held(
            "runtime checkpoint does not match its session writer lease",
        ));
    }
    if lease.reserved_event.is_none() {
        return Err(SessionError::lease_held(
            "runtime checkpoint writer did not reserve a transcript event",
        ));
    }
    if links != checkpoint.links() {
        return Err(SessionError::corrupt(format!(
            "object {object_id} links disagree with its manifest payload"
        )));
    }
    verify_runtime_checkpoint_replay(
        store,
        &namespace.event_index,
        &checkpoint.branch_head,
        root,
        checkpoint.base_cursor,
        &checkpoint.journal,
    )
}

/// Assigns a workspace-local name to a session.
pub fn rename_session(
    path: &Path,
    workspace_root: &Path,
    session: &str,
    name: &str,
) -> Result<(), SessionError> {
    validate_session_name(name)?;
    if !path.exists() {
        return Err(SessionError::not_found(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let mut store = open_existing(path, StoreAccess::ReadWrite)?;
    let namespace = SessionNamespace::new(workspace_root);
    let transaction = store.transaction().map_err(session_store_error)?;
    let heads = load_heads_in(&transaction, &namespace)?;
    if !heads.contains_key(session) {
        return Err(SessionError::not_found(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let catalog = load_metadata_in(&transaction, &namespace)?;
    let mut metadata = catalog.entries;
    ensure_unique_session_name(&metadata, name, Some(session))?;
    let now = Utc::now().timestamp_millis();
    let metadata = metadata
        .entry(session.to_owned())
        .or_insert_with(|| SessionMetadata::new(session, None, now));
    metadata.name = Some(name.to_owned());
    let metadata_id = put_typed(&transaction, METADATA, metadata, Vec::new())?;
    transaction
        .move_ref(
            &namespace.metadata_ref(session),
            catalog.heads.get(session),
            &metadata_id,
        )
        .map_err(session_store_error)?;
    transaction.commit().map_err(session_store_error)
}

struct DeletionPlan {
    head: ObjectId,
    metadata_head: Option<ObjectId>,
    name: Option<String>,
    last_event: Option<usize>,
    active: Option<String>,
    replacement: Option<String>,
    expected_heads: BTreeMap<String, ObjectId>,
}

/// Decides what a deletion changes, reading everything under one snapshot.
fn plan_session_deletion(
    store: &ContentStore,
    namespace: &SessionNamespace,
    session: &str,
) -> Result<DeletionPlan, SessionError> {
    ensure_no_writer(store, namespace, session)?;
    let mut heads = load_heads(store, namespace)?;
    let Some(head) = heads.remove(session) else {
        return Err(SessionError::not_found(format!(
            "session {session} does not exist in this workspace"
        )));
    };
    let catalog = load_metadata(store, namespace)?;
    let name = catalog
        .entries
        .get(session)
        .and_then(|metadata| metadata.name.clone());
    let root = store
        .setting(&namespace.root_setting)
        .map_err(session_store_error)?;
    let Some(root) = root else {
        return Err(SessionError::corrupt("session workspace root is missing"));
    };
    let root = load_root(store, root, namespace)?;
    let last_event = if head == root {
        None
    } else {
        let event = indexed_event_id(store, &namespace.event_index, &head)?;
        session_event_position(event)
    };
    let active = store
        .setting(&namespace.active_branch_setting)
        .map_err(session_store_error)?;
    let replacement = if active_branch_name(active.as_deref()) == session {
        let summaries = build_session_summaries(store, namespace, &root, &heads, &catalog.entries)?;
        summaries.first().map(|summary| summary.id.clone())
    } else {
        None
    };
    let mut expected_heads = heads;
    expected_heads.insert(session.to_owned(), head.clone());
    Ok(DeletionPlan {
        head,
        metadata_head: catalog.heads.get(session).cloned(),
        name,
        last_event,
        active,
        replacement,
        expected_heads,
    })
}

fn active_branch_name(active: Option<&str>) -> &str {
    active.unwrap_or(super::schema::DEFAULT_BRANCH)
}

fn ensure_no_writer(
    store: &ContentStore,
    namespace: &SessionNamespace,
    session: &str,
) -> Result<(), SessionError> {
    let writer = store
        .ref_target(&namespace.writer_ref(session))
        .map_err(session_store_error)?;
    let checkpoints = store
        .refs(&namespace.session_checkpoint_prefix(session))
        .map_err(session_store_error)?;
    reject_in_flight_write(session, writer, &checkpoints)
}

fn ensure_no_writer_in(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
    session: &str,
) -> Result<(), SessionError> {
    let writer = transaction
        .ref_target(&namespace.writer_ref(session))
        .map_err(session_store_error)?;
    let checkpoints = transaction
        .refs(&namespace.session_checkpoint_prefix(session))
        .map_err(session_store_error)?;
    reject_in_flight_write(session, writer, &checkpoints)
}

fn reject_in_flight_write(
    session: &str,
    writer: Option<ObjectId>,
    checkpoints: &[(String, ObjectId)],
) -> Result<(), SessionError> {
    if writer.is_some() {
        return Err(SessionError::lease_held(format!(
            "session {session} has an active writer and cannot be deleted"
        )));
    }
    if !checkpoints.is_empty() {
        return Err(SessionError::lease_held(format!(
            "session {session} has runtime checkpoints and cannot be deleted"
        )));
    }
    Ok(())
}

/// Removes a session's branch heads and metadata; its objects stay until a prune.
pub fn delete_session(
    path: &Path,
    workspace_root: &Path,
    session: &str,
) -> Result<SessionDeletion, SessionError> {
    if !path.exists() {
        return Err(SessionError::not_found(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let mut store = open_existing(path, StoreAccess::ReadWrite)?;
    let namespace = SessionNamespace::new(workspace_root);
    let plan = {
        let snapshot = store.snapshot().map_err(session_store_error)?;
        plan_session_deletion(&snapshot, &namespace, session)?
    };
    let transaction = store.transaction().map_err(session_store_error)?;
    let actual_heads = load_heads_in(&transaction, &namespace)?;
    if actual_heads != plan.expected_heads {
        return Err(SessionError::conflict(
            "session catalog changed while deletion was being prepared",
        ));
    }
    ensure_no_writer_in(&transaction, &namespace, session)?;
    let current_active = transaction
        .setting(&namespace.active_branch_setting)
        .map_err(session_store_error)?;
    if current_active != plan.active {
        return Err(SessionError::conflict(
            "active session changed while deletion was being prepared",
        ));
    }
    transaction
        .delete_ref(&namespace.branch_ref(session), &plan.head)
        .map_err(session_store_error)?;
    if let Some(metadata_head) = &plan.metadata_head {
        transaction
            .delete_ref(&namespace.metadata_ref(session), metadata_head)
            .map_err(session_store_error)?;
    }
    if active_branch_name(plan.active.as_deref()) == session {
        match &plan.replacement {
            Some(replacement) => transaction
                .set_setting(&namespace.active_branch_setting, replacement)
                .map_err(session_store_error)?,
            None => transaction
                .delete_setting(&namespace.active_branch_setting, session)
                .map_err(session_store_error)?,
        }
    }
    transaction.commit().map_err(session_store_error)?;
    Ok(SessionDeletion {
        id: session.to_owned(),
        name: plan.name,
        last_event: plan.last_event,
    })
}

/// Checks the rules a session name must satisfy.
pub fn validate_session_name(name: &str) -> Result<(), SessionError> {
    if name.trim().is_empty() {
        return Err(SessionError::invalid("session name cannot be empty"));
    }
    if name.chars().count() > 64 {
        return Err(SessionError::invalid(
            "session name cannot exceed 64 characters",
        ));
    }
    for character in name.chars() {
        if character.is_control() {
            return Err(SessionError::invalid(
                "session name cannot contain control characters",
            ));
        }
    }
    Ok(())
}

pub(crate) fn resolve_session<'a>(
    summaries: &'a [SessionSummary],
    query: &str,
) -> Result<&'a SessionSummary, SessionError> {
    for summary in summaries {
        if summary.id == query {
            return Ok(summary);
        }
    }
    let mut candidates = Vec::new();
    for summary in summaries {
        let name_matches = match &summary.name {
            Some(name) => name.eq_ignore_ascii_case(query),
            None => false,
        };
        let id = summary.id.strip_prefix("session-").unwrap_or(&summary.id);
        let id_matches = summary.id.starts_with(query) || id.starts_with(query);
        if name_matches || id_matches {
            candidates.push(summary);
        }
    }
    match candidates.as_slice() {
        [summary] => Ok(*summary),
        [] => Err(SessionError::not_found(format!(
            "session {query} does not exist in this workspace"
        ))),
        [_first, _second, ..] => Err(SessionError::invalid(format!(
            "session selector {query} is ambiguous"
        ))),
    }
}

/// Returns the abbreviated form of a session id used in listings.
pub fn short_session_id(id: &str) -> String {
    let id = id.strip_prefix("session-").unwrap_or(id);
    let mut short = String::new();
    let mut count = 0_usize;
    for character in id.chars() {
        if count == 6 {
            break;
        }
        short.push(character);
        count = count.saturating_add(1);
    }
    short
}

fn heads_from_refs(
    namespace: &SessionNamespace,
    refs: Vec<(String, ObjectId)>,
) -> Result<BTreeMap<String, ObjectId>, SessionError> {
    let mut heads = BTreeMap::new();
    for (name, id) in refs {
        let Some(name) = namespace.branch_name(&name) else {
            return Err(SessionError::corrupt(
                "session ref has an invalid branch name",
            ));
        };
        heads.insert(name.to_owned(), id);
    }
    Ok(heads)
}

pub(super) fn load_heads(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<BTreeMap<String, ObjectId>, SessionError> {
    let refs = store
        .refs(&namespace.branch_prefix)
        .map_err(session_store_error)?;
    heads_from_refs(namespace, refs)
}

fn load_heads_in(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
) -> Result<BTreeMap<String, ObjectId>, SessionError> {
    let refs = transaction
        .refs(&namespace.branch_prefix)
        .map_err(session_store_error)?;
    heads_from_refs(namespace, refs)
}

fn version_mismatch(version: &str, path: &Path) -> SessionError {
    SessionError::version(format!(
        "unsupported SQLite session-store version {version}; expected {FORMAT_VERSION}. \
         ansi does not migrate stores: move {} aside to start fresh, or pass \
         --session-store to keep using another file",
        path.display()
    ))
}

/// Accepts a store only when both the header stamp and the setting agree
/// with this binary's format, treating each as unset when it is absent; an
/// empty database is fine because a read-write open initializes it.
pub(super) fn validate_store_version(
    store: &ContentStore,
    path: &Path,
) -> Result<(), SessionError> {
    let user_version = store.user_version().map_err(session_store_error)?;
    if user_version != 0 && user_version != FORMAT_USER_VERSION {
        return Err(version_mismatch(&user_version.to_string(), path));
    }
    if !store.has_schema().map_err(session_store_error)? {
        return Ok(());
    }
    let version = store.setting(FORMAT_SETTING).map_err(session_store_error)?;
    match version.as_deref() {
        None | Some(FORMAT_VERSION) => Ok(()),
        Some(version) => Err(version_mismatch(version, path)),
    }
}

fn metadata_from_refs(
    store: &ContentStore,
    namespace: &SessionNamespace,
    refs: Vec<(String, ObjectId)>,
) -> Result<SessionMetadataCatalog, SessionError> {
    let mut entries = BTreeMap::new();
    let mut heads = BTreeMap::new();
    for (name, id) in refs {
        let Some(session) = name.strip_prefix(&namespace.metadata_prefix) else {
            return Err(SessionError::corrupt(
                "session metadata ref has an invalid namespace",
            ));
        };
        let manifest = get_unlinked_typed::<SessionMetadata>(store, &id, METADATA)?;
        if manifest.session_id != session {
            return Err(SessionError::corrupt(format!(
                "session metadata {id} belongs to {}, expected {session}",
                manifest.session_id
            )));
        }
        entries.insert(session.to_owned(), manifest);
        heads.insert(session.to_owned(), id);
    }
    Ok(SessionMetadataCatalog { entries, heads })
}

pub(super) fn load_metadata(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<SessionMetadataCatalog, SessionError> {
    let refs = store
        .refs(&namespace.metadata_prefix)
        .map_err(session_store_error)?;
    metadata_from_refs(store, namespace, refs)
}

/// Loads metadata inside a write transaction, where object reads must go
/// through the transaction to see its own snapshot.
fn load_metadata_in(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
) -> Result<SessionMetadataCatalog, SessionError> {
    let refs = transaction
        .refs(&namespace.metadata_prefix)
        .map_err(session_store_error)?;
    let mut entries = BTreeMap::new();
    let mut heads = BTreeMap::new();
    for (name, id) in refs {
        let Some(session) = name.strip_prefix(&namespace.metadata_prefix) else {
            return Err(SessionError::corrupt(
                "session metadata ref has an invalid namespace",
            ));
        };
        let manifest = super::codec::get_typed_from_transaction::<SessionMetadata>(
            transaction,
            &id,
            METADATA,
        )?;
        if manifest.session_id != session {
            return Err(SessionError::corrupt(format!(
                "session metadata {id} belongs to {}, expected {session}",
                manifest.session_id
            )));
        }
        entries.insert(session.to_owned(), manifest);
        heads.insert(session.to_owned(), id);
    }
    Ok(SessionMetadataCatalog { entries, heads })
}

pub(super) fn ensure_unique_session_name(
    metadata: &BTreeMap<String, SessionMetadata>,
    name: &str,
    current_session: Option<&str>,
) -> Result<(), SessionError> {
    validate_session_name(name)?;
    for (session, metadata) in metadata {
        if Some(session.as_str()) == current_session {
            continue;
        }
        let Some(existing) = metadata.name.as_deref() else {
            continue;
        };
        if existing.eq_ignore_ascii_case(name) {
            return Err(SessionError::invalid(format!(
                "session name {name} is already used by {session}"
            )));
        }
    }
    Ok(())
}

impl SessionMetadata {
    pub(super) fn new(session: &str, name: Option<String>, now: i64) -> Self {
        Self {
            session_id: session.to_owned(),
            name,
            preview: None,
            created_at_millis: now,
            updated_at_millis: now,
        }
    }
}

pub(super) fn updated_session_metadata(
    metadata: Option<&SessionMetadata>,
    session: &str,
    events: &[TranscriptEntry],
) -> SessionMetadata {
    let now = Utc::now().timestamp_millis();
    let mut metadata = match metadata {
        Some(metadata) => metadata.clone(),
        None => SessionMetadata::new(session, None, now),
    };
    metadata.updated_at_millis = now;
    if metadata.preview.is_some() {
        return metadata;
    }
    for event in events {
        let preview = session_preview(&event.input);
        if preview.is_some() {
            metadata.preview = preview;
            return metadata;
        }
    }
    metadata
}

pub(super) fn checkpoint_count(
    store: &ContentStore,
    namespace: &SessionNamespace,
    session: &str,
) -> Result<usize, SessionError> {
    let refs = store
        .refs(&namespace.session_checkpoint_prefix(session))
        .map_err(session_store_error)?;
    Ok(refs.len())
}

pub(super) fn build_session_summaries(
    store: &ContentStore,
    namespace: &SessionNamespace,
    root: &ObjectId,
    heads: &BTreeMap<String, ObjectId>,
    metadata: &BTreeMap<String, SessionMetadata>,
) -> Result<Vec<SessionSummary>, SessionError> {
    let mut summaries = Vec::new();
    for (id, head) in heads {
        let last_event = if head == root {
            None
        } else {
            let event = indexed_event_id(store, &namespace.event_index, head)?;
            session_event_position(event)
        };
        let metadata = metadata.get(id);
        let (name, preview, created_at_millis, updated_at_millis) =
            session_metadata_fields(metadata);
        let preview = match preview {
            Some(preview) => Some(preview),
            None => load_event_preview(store, root, head)?,
        };
        summaries.push(SessionSummary {
            id: id.clone(),
            name,
            preview,
            updated_at_millis,
            last_event,
            created_at_millis,
            checkpoint_count: checkpoint_count(store, namespace, id)?,
        });
    }
    sort_session_summaries(&mut summaries);
    Ok(summaries)
}

pub(super) fn sort_session_summaries(summaries: &mut [SessionSummary]) {
    summaries.sort_by(|left, right| {
        let ordering = right
            .updated_at_millis
            .unwrap_or_default()
            .cmp(&left.updated_at_millis.unwrap_or_default());
        if ordering != Ordering::Equal {
            return ordering;
        }
        let ordering = right
            .last_event
            .unwrap_or_default()
            .cmp(&left.last_event.unwrap_or_default());
        if ordering != Ordering::Equal {
            return ordering;
        }
        left.id.cmp(&right.id)
    });
}

pub(super) fn session_metadata_fields(
    metadata: Option<&SessionMetadata>,
) -> (Option<String>, Option<String>, Option<i64>, Option<i64>) {
    match metadata {
        Some(metadata) => (
            metadata.name.clone(),
            metadata.preview.clone(),
            Some(metadata.created_at_millis),
            Some(metadata.updated_at_millis),
        ),
        None => (None, None, None, None),
    }
}

fn load_event_preview(
    store: &ContentStore,
    root: &ObjectId,
    head: &ObjectId,
) -> Result<Option<String>, SessionError> {
    if head == root {
        return Ok(None);
    }
    let input = load_event_preview_input(store, head)?;
    Ok(session_preview(&input))
}

pub(super) fn session_preview(input: &SessionInput) -> Option<String> {
    let text = match input {
        SessionInput::Text(text) => text,
        SessionInput::Shell(_) | SessionInput::Diff | SessionInput::Recovery => return None,
    };
    let mut normalized = String::new();
    let mut separated = false;
    for character in text.chars() {
        if character.is_whitespace() {
            separated = !normalized.is_empty();
            continue;
        }
        if separated {
            normalized.push(' ');
            separated = false;
        }
        normalized.push(character);
    }
    let text = normalized;
    if text.is_empty() {
        return None;
    }
    let mut preview = String::new();
    let mut count = 0_usize;
    for character in text.chars() {
        if count == 80 {
            preview.push('…');
            break;
        }
        preview.push(character);
        count = count.saturating_add(1);
    }
    Some(preview)
}

pub(super) fn session_event_position(event: TranscriptEventId) -> Option<usize> {
    usize::try_from(event.0).ok()
}

/// Creates the workspace root and stamps the store format in both the
/// header and the settings table.
pub(super) fn initialize_scope(
    store: &mut ContentStore,
    namespace: &SessionNamespace,
) -> Result<ObjectId, SessionError> {
    let transaction = store.transaction().map_err(session_store_error)?;
    let manifest = SessionRootManifest {
        version: ROOT_MANIFEST_VERSION,
        workspace_root: namespace.workspace_root.clone(),
    };
    let root = put_typed(&transaction, ROOT, &manifest, Vec::new())?;
    transaction
        .set_user_version(FORMAT_USER_VERSION)
        .map_err(session_store_error)?;
    transaction
        .set_setting(FORMAT_SETTING, FORMAT_VERSION)
        .map_err(session_store_error)?;
    transaction
        .set_setting(&namespace.root_setting, root.as_str())
        .map_err(session_store_error)?;
    transaction
        .set_setting(&namespace.event_high_water, "0")
        .map_err(session_store_error)?;
    transaction.commit().map_err(session_store_error)?;
    Ok(root)
}
