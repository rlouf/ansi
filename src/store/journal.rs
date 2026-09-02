//! Persists the session event graph through content-addressed SQLite objects.
//!
//! [`ContentSessionStore`] is one workspace's view of a shared store. Reads
//! that need exactness go to the store under one snapshot; the cached
//! [`MetadataView`] serves write paths and refreshes whenever another
//! connection has committed. See [`schema`] for the object graph.

mod catalog;
mod codec;
mod events;
mod lease;
mod lineage;
mod provenance;
mod schema;
#[cfg(test)]
mod tests;

#[cfg(feature = "terminal")]
pub(crate) use self::catalog::inspect_session;
pub(crate) use self::catalog::resolve_session;
pub use self::catalog::{
    delete_session, list_sessions, prune_store, rebuild_store, rename_session, short_session_id,
    validate_session_name, verify_store,
};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::Utc;

use self::catalog::{
    build_session_summaries, checkpoint_count, ensure_unique_session_name, initialize_scope,
    load_heads, load_metadata, open_store, session_event_position, session_metadata_fields,
    sort_session_summaries, updated_session_metadata,
};
use self::codec::{put_typed, session_store_error};
use self::events::{
    JournalEncoder, Provenance, get_journal_events, get_persisted_projection_facts,
};
use self::lease::{SessionWriteGuard, active_branch_setting, validate_writer_lease};
use self::lineage::{
    event_position, indexed_event_id, indexed_event_object, load_event_lineage,
    load_event_lineage_journal_ids, load_root, parent_object_id,
};
use self::schema::{
    EVENT, EventManifest, METADATA, REPL_OUTPUT, SESSION_APPEND_PRODUCER, SESSION_INPUT,
    SessionMetadata, SessionNamespace,
};
use crate::runtime::journal::{ProjectionFact, SessionEvent, SessionProjection};
use crate::store::content::{ContentStore, Derivation, ObjectId, StoreTransaction};
use crate::transcript::{
    SessionError, SessionInput, SessionTranscript, TranscriptEntry, TranscriptEventId,
};

/// Counts what one verification checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreVerificationReport {
    /// Objects whose hashes and links were checked.
    pub objects: usize,
    /// Derivations whose inputs and outputs resolve.
    pub derivations: usize,
    /// Refs that point at existing objects.
    pub refs: usize,
    /// Event index rows that match their objects.
    pub index_entries: usize,
    /// Workspaces whose lineages replayed.
    pub workspaces: usize,
    /// Sessions whose projections replayed.
    pub sessions: usize,
}

/// Counts what one index rebuild recomputed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreRebuildReport {
    /// Workspaces whose indexes were rebuilt.
    pub workspaces: usize,
    /// Event index rows written.
    pub index_entries: usize,
}

/// Counts what one prune removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorePruneReport {
    /// Workspaces whose indexes were pruned.
    pub workspaces: usize,
    /// Event index rows dropped.
    pub index_entries: usize,
    /// Objects deleted.
    pub objects: usize,
    /// Derivations deleted.
    pub derivations: usize,
}

pub(crate) struct ContentSessionStore {
    store: ContentStore,
    path: PathBuf,
    namespace: SessionNamespace,
    root: ObjectId,
    /// Branch heads as this process's transcript last saw them.
    ///
    /// These are optimistic-concurrency expectations, not a cache: they move
    /// only with this process's own writes, so a branch another process moved
    /// surfaces as a conflict at the next write instead of silently rebasing
    /// a stale transcript onto it. Read paths that list branches read the
    /// store instead.
    heads: BTreeMap<String, ObjectId>,
    metadata: MetadataView,
    /// Metadata of a fresh session that has not persisted its first event;
    /// it becomes durable with that event and stays absent otherwise.
    pending_metadata: Option<SessionMetadata>,
    write_guard: Option<SessionWriteGuard>,
}

/// The session metadata of one workspace as of one `data_version`.
///
/// Write paths refresh it before use so a rename made by another process is
/// carried forward instead of conflicting with the metadata ref.
struct MetadataView {
    data_version: i64,
    entries: BTreeMap<String, SessionMetadata>,
    heads: BTreeMap<String, ObjectId>,
}

impl MetadataView {
    fn load(store: &ContentStore, namespace: &SessionNamespace) -> Result<Self, SessionError> {
        let data_version = store.data_version().map_err(session_store_error)?;
        let catalog = load_metadata(store, namespace)?;
        Ok(Self {
            data_version,
            entries: catalog.entries,
            heads: catalog.heads,
        })
    }
}

/// Describes one stored session for listings and selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// Stores the stable session identifier.
    pub id: String,
    /// Stores the workspace-local name, if assigned.
    pub name: Option<String>,
    /// Stores the first submitted prompt, if any.
    pub preview: Option<String>,
    /// Stores the last update as Unix milliseconds.
    pub updated_at_millis: Option<i64>,
    /// Stores the last transcript event number.
    pub last_event: Option<usize>,
    /// Stores the creation time as Unix milliseconds.
    pub created_at_millis: Option<i64>,
    /// Stores the number of recovery checkpoints still pending.
    pub checkpoint_count: usize,
}

#[cfg(feature = "terminal")]
pub(crate) struct SessionSnapshot {
    pub(crate) summary: SessionSummary,
    pub(crate) log: SessionTranscript,
    pub(crate) checkpoints: Vec<SessionEvent>,
    store: ContentSessionStore,
}

#[cfg(feature = "terminal")]
impl SessionSnapshot {
    pub(crate) fn entry_events(
        &self,
        id: TranscriptEventId,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.store.load_entry_events(id)
    }
}

/// Reports what deleting a session changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDeletion {
    /// Stores id.
    pub id: String,
    /// Stores name.
    pub name: Option<String>,
    /// Stores last event.
    pub last_event: Option<usize>,
}

pub(crate) struct RecoveredSessionWrite {
    pub(crate) session: String,
    pub(crate) base_cursor: usize,
    pub(crate) input: SessionInput,
    pub(crate) turn: Option<u64>,
    pub(crate) events: Vec<SessionEvent>,
    pub(crate) event_id: TranscriptEventId,
}

pub(crate) struct SessionWriteReservation {
    pub(crate) event: Option<TranscriptEventId>,
    pub(crate) event_high_water: u64,
}

#[derive(Clone, Copy)]
enum SessionLoad {
    Lineage,
    Catalog,
}

#[derive(Clone, Copy)]
enum SessionSelection<'a> {
    Active,
    Fresh { id: &'a str, name: Option<&'a str> },
    Named(&'a str),
}

/// Whether an open may create or change anything in the file.
#[derive(Clone, Copy)]
enum StoreAccess {
    ReadWrite,
    ReadOnly,
}

struct OpenedWorkspace {
    root: ObjectId,
    heads: BTreeMap<String, ObjectId>,
    metadata: MetadataView,
    active_branch: String,
    branches: BTreeMap<String, Option<TranscriptEventId>>,
    catalog: BTreeMap<TranscriptEventId, TranscriptEntry>,
    event_high_water: usize,
    pending_metadata: Option<SessionMetadata>,
}

fn load_event_high_water(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<usize, SessionError> {
    let value = store
        .setting(&namespace.event_high_water)
        .map_err(session_store_error)?;
    let Some(value) = value else {
        return Err(SessionError::corrupt(
            "workspace event high-water is missing",
        ));
    };
    parse_event_high_water(&value)
}

fn parse_event_high_water(value: &str) -> Result<usize, SessionError> {
    value.parse().map_err(|error| {
        SessionError::corrupt(format!("workspace event high-water is invalid: {error}"))
    })
}

fn persisted_event_count(event_high_water: usize) -> Result<u64, SessionError> {
    u64::try_from(event_high_water)
        .map_err(|error| SessionError::invalid(format!("too many session events: {error}")))
}

fn missing_session(session: &str) -> SessionError {
    SessionError::not_found(format!(
        "session {session} does not exist in this workspace"
    ))
}

/// Maps every branch head to its transcript event id, with the workspace
/// root standing for an empty branch.
fn branch_heads(
    store: &ContentStore,
    namespace: &SessionNamespace,
    heads: &BTreeMap<String, ObjectId>,
    root: &ObjectId,
) -> Result<BTreeMap<String, Option<TranscriptEventId>>, SessionError> {
    let mut branches = BTreeMap::new();
    for (name, head) in heads {
        let head = if head == root {
            None
        } else {
            Some(indexed_event_id(store, &namespace.event_index, head)?)
        };
        branches.insert(name.clone(), head);
    }
    Ok(branches)
}

fn select_branch(
    store: &ContentStore,
    namespace: &SessionNamespace,
    heads: &BTreeMap<String, ObjectId>,
    selection: SessionSelection<'_>,
) -> Result<String, SessionError> {
    match selection {
        SessionSelection::Active => active_branch_setting(store, namespace),
        SessionSelection::Fresh { id, name: _ } => Ok(id.to_owned()),
        SessionSelection::Named(session) => {
            let lease = store
                .ref_target(&namespace.writer_ref(session))
                .map_err(session_store_error)?;
            if !heads.contains_key(session) && lease.is_none() {
                return Err(missing_session(session));
            }
            Ok(session.to_owned())
        }
    }
}

/// Adds the selected branch to the transcript when it has no head yet.
fn place_selection(
    branches: &mut BTreeMap<String, Option<TranscriptEventId>>,
    selection: SessionSelection<'_>,
    active_branch: &str,
) -> Result<(), SessionError> {
    match selection {
        SessionSelection::Active => {
            if branches.is_empty() {
                branches.insert(active_branch.to_owned(), None);
            }
        }
        SessionSelection::Fresh { id: _, name: _ } => {
            if branches.insert(active_branch.to_owned(), None).is_some() {
                return Err(SessionError::corrupt(format!(
                    "generated session id {active_branch} already exists"
                )));
            }
        }
        SessionSelection::Named(_) => {
            branches.entry(active_branch.to_owned()).or_insert(None);
        }
    }
    Ok(())
}

fn open_workspace(
    store: &ContentStore,
    namespace: &SessionNamespace,
    load: SessionLoad,
    selection: SessionSelection<'_>,
) -> Result<OpenedWorkspace, SessionError> {
    let root = store
        .setting(&namespace.root_setting)
        .map_err(session_store_error)?;
    let Some(root) = root else {
        return Err(SessionError::corrupt("session workspace root is missing"));
    };
    let root = load_root(store, root, namespace)?;
    let event_high_water = load_event_high_water(store, namespace)?;
    let heads = load_heads(store, namespace)?;
    let metadata = MetadataView::load(store, namespace)?;
    let active_branch = select_branch(store, namespace, &heads, selection)?;
    let mut branches = branch_heads(store, namespace, &heads, &root)?;
    place_selection(&mut branches, selection, &active_branch)?;
    let catalog = match load {
        SessionLoad::Lineage => {
            let head = heads.get(&active_branch).unwrap_or(&root);
            load_event_lineage(store, &namespace.event_index, head, &root)?
        }
        SessionLoad::Catalog => BTreeMap::new(),
    };
    let pending_metadata = match selection {
        SessionSelection::Fresh { id, name } => {
            if let Some(name) = name {
                ensure_unique_session_name(&metadata.entries, name, None)?;
            }
            let now = Utc::now().timestamp_millis();
            Some(SessionMetadata::new(id, name.map(str::to_owned), now))
        }
        SessionSelection::Active | SessionSelection::Named(_) => None,
    };
    Ok(OpenedWorkspace {
        root,
        heads,
        metadata,
        active_branch,
        branches,
        catalog,
        event_high_water,
        pending_metadata,
    })
}

impl ContentSessionStore {
    pub(crate) fn open(
        path: &Path,
        workspace_root: &Path,
    ) -> Result<(Self, SessionTranscript), SessionError> {
        Self::open_with(
            path,
            workspace_root,
            SessionLoad::Lineage,
            SessionSelection::Active,
            StoreAccess::ReadWrite,
        )
    }

    pub(crate) fn open_fresh_named(
        path: &Path,
        workspace_root: &Path,
        session: &str,
        name: Option<&str>,
    ) -> Result<(Self, SessionTranscript), SessionError> {
        Self::open_with(
            path,
            workspace_root,
            SessionLoad::Catalog,
            SessionSelection::Fresh { id: session, name },
            StoreAccess::ReadWrite,
        )
    }

    pub(crate) fn open_named(
        path: &Path,
        workspace_root: &Path,
        session: &str,
    ) -> Result<(Self, SessionTranscript), SessionError> {
        Self::open_with(
            path,
            workspace_root,
            SessionLoad::Lineage,
            SessionSelection::Named(session),
            StoreAccess::ReadWrite,
        )
    }

    fn open_with(
        path: &Path,
        workspace_root: &Path,
        load: SessionLoad,
        selection: SessionSelection<'_>,
        access: StoreAccess,
    ) -> Result<(Self, SessionTranscript), SessionError> {
        let mut store = open_store(path, access)?;
        let namespace = SessionNamespace::new(workspace_root);
        let root = store
            .setting(&namespace.root_setting)
            .map_err(session_store_error)?;
        if root.is_none() {
            match selection {
                SessionSelection::Named(session) => return Err(missing_session(session)),
                SessionSelection::Active | SessionSelection::Fresh { id: _, name: _ } => {
                    initialize_scope(&mut store, &namespace)?;
                }
            }
        }
        let opened = {
            let snapshot = store.snapshot().map_err(session_store_error)?;
            open_workspace(&snapshot, &namespace, load, selection)?
        };
        let OpenedWorkspace {
            root,
            heads,
            metadata,
            active_branch,
            branches,
            catalog,
            event_high_water,
            pending_metadata,
        } = opened;
        let log = SessionTranscript::from_persisted(
            catalog,
            persisted_event_count(event_high_water)?,
            branches,
            active_branch,
        );
        log.validate()?;
        Ok((
            Self {
                store,
                path: path.to_path_buf(),
                namespace,
                root,
                heads,
                metadata,
                pending_metadata,
                write_guard: None,
            },
            log,
        ))
    }

    /// Reloads the metadata view when another connection committed since it
    /// was taken; this connection's own commits update it in place.
    fn refresh_metadata(&mut self) -> Result<(), SessionError> {
        let data_version = self.store.data_version().map_err(session_store_error)?;
        if data_version == self.metadata.data_version {
            return Ok(());
        }
        let snapshot = self.store.snapshot().map_err(session_store_error)?;
        let metadata = MetadataView::load(&snapshot, &self.namespace)?;
        drop(snapshot);
        self.metadata = metadata;
        Ok(())
    }

    fn session_metadata(&self, session: &str) -> Option<&SessionMetadata> {
        if let Some(pending) = &self.pending_metadata
            && pending.session_id == session
        {
            return Some(pending);
        }
        self.metadata.entries.get(session)
    }

    pub(crate) fn load_entry_events(
        &self,
        event: TranscriptEventId,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        let snapshot = self.store.snapshot().map_err(session_store_error)?;
        validate_persisted_event(&snapshot, &self.namespace, event)?;
        let id = indexed_event_object(&snapshot, &self.namespace.event_index, event)?;
        let manifest = lineage::get_event_manifest(&snapshot, &id)?;
        get_journal_events(&snapshot, &manifest.journal)
    }

    pub(crate) fn replay_projection_lineage<E>(
        &self,
        head: Option<TranscriptEventId>,
        mut apply: impl FnMut(&[ProjectionFact]) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<SessionError>,
    {
        let Some(head) = head else {
            return Ok(());
        };
        let snapshot = self.store.snapshot().map_err(session_store_error)?;
        let journals = self.lineage_journals(&snapshot, head)?;
        for journal in &journals {
            let facts = get_persisted_projection_facts(&snapshot, journal).map_err(E::from)?;
            #[cfg(test)]
            let _guard = tests::ReplayJournalGuard::begin();
            apply(&facts)?;
        }
        Ok(())
    }

    fn lineage_journals(
        &self,
        store: &ContentStore,
        head: TranscriptEventId,
    ) -> Result<Vec<Vec<ObjectId>>, SessionError> {
        validate_persisted_event(store, &self.namespace, head)?;
        let head = indexed_event_object(store, &self.namespace.event_index, head)?;
        load_event_lineage_journal_ids(store, &self.namespace.event_index, &head, &self.root)
    }

    pub(crate) fn validate_projection_lineage(
        &self,
        head: Option<TranscriptEventId>,
    ) -> Result<(), SessionError> {
        let mut projection = SessionProjection::empty();
        self.replay_projection_lineage(head, |facts| {
            for fact in facts {
                projection.apply_fact(fact).map_err(|error| {
                    SessionError::corrupt(format!("invalid session replay: {error}"))
                })?;
            }
            Ok(())
        })
    }

    /// Returns the session's name as of the last metadata refresh, or the
    /// name a fresh session was opened with.
    pub(crate) fn display_name(&self, session: &str) -> Option<&str> {
        let metadata = self.session_metadata(session)?;
        metadata.name.as_deref()
    }

    pub(crate) fn summaries(
        &self,
        log: &SessionTranscript,
    ) -> Result<Vec<SessionSummary>, SessionError> {
        let snapshot = self.store.snapshot().map_err(session_store_error)?;
        let heads = load_heads(&snapshot, &self.namespace)?;
        let metadata = load_metadata(&snapshot, &self.namespace)?.entries;
        let mut summaries =
            build_session_summaries(&snapshot, &self.namespace, &self.root, &heads, &metadata)?;
        for (id, head) in log.branches() {
            if heads.contains_key(id) {
                continue;
            }
            let (name, preview, created_at_millis, updated_at_millis) =
                session_metadata_fields(self.session_metadata(id));
            summaries.push(SessionSummary {
                id: id.clone(),
                name,
                preview,
                updated_at_millis,
                created_at_millis,
                checkpoint_count: checkpoint_count(&snapshot, &self.namespace, id)?,
                last_event: match head {
                    Some(head) => session_event_position(*head),
                    None => None,
                },
            });
        }
        sort_session_summaries(&mut summaries);
        Ok(summaries)
    }

    pub(crate) fn load_branch_log(
        &self,
        active_branch: String,
    ) -> Result<SessionTranscript, SessionError> {
        let snapshot = self.store.snapshot().map_err(session_store_error)?;
        let heads = load_heads(&snapshot, &self.namespace)?;
        let Some(head) = heads.get(&active_branch) else {
            return Err(missing_session(&active_branch));
        };
        let catalog = load_event_lineage(&snapshot, &self.namespace.event_index, head, &self.root)?;
        let branches = branch_heads(&snapshot, &self.namespace, &heads, &self.root)?;
        let event_high_water = load_event_high_water(&snapshot, &self.namespace)?;
        let log = SessionTranscript::from_persisted(
            catalog,
            persisted_event_count(event_high_water)?,
            branches,
            active_branch,
        );
        log.validate()?;
        Ok(log)
    }

    /// Appends the transcript's pending event and releases the write.
    ///
    /// The whole append is one immediate transaction: objects, branch head,
    /// metadata, index row, active-branch selection, and lease release land
    /// together or not at all, so a failed persist can simply be retried.
    pub(crate) fn persist(&mut self, log: &SessionTranscript) -> Result<(), SessionError> {
        self.refresh_metadata()?;
        let Some(guard) = self.write_guard.as_ref() else {
            return Err(SessionError::lease_held(
                "session persist has no active write guard",
            ));
        };
        let pending = pending_event(guard, log)?;
        let metadata = if log.pending().is_empty() {
            None
        } else {
            Some(updated_session_metadata(
                self.session_metadata(&guard.session),
                &guard.session,
                log.pending(),
            ))
        };
        let expected_lease = guard.manifest();
        let transaction = self.store.transaction().map_err(session_store_error)?;
        validate_writer_lease(
            &transaction,
            &self.namespace,
            &guard.lease_ref,
            &guard.lease_object,
            &expected_lease,
        )?;
        check_reserved_high_water(&transaction, &self.namespace, guard.reserved_high_water)?;
        let event_ids = put_pending_events(
            &transaction,
            &self.namespace,
            &self.root,
            log.pending(),
            pending.persisted_boundary,
        )?;
        let active_head = advance_branch_head(
            &transaction,
            &self.namespace,
            &self.root,
            guard,
            log,
            pending.persisted_boundary,
            &event_ids,
        )?;
        let metadata_head = match &metadata {
            Some(metadata) => Some(put_session_metadata(
                &transaction,
                &self.namespace,
                self.metadata.heads.get(&guard.session),
                &guard.session,
                metadata,
            )?),
            None => None,
        };
        for (event, event_id) in log.pending().iter().zip(&event_ids) {
            transaction
                .append_index(
                    &self.namespace.event_index,
                    event_position(event.id)?,
                    event_id,
                )
                .map_err(session_store_error)?;
        }
        transaction
            .set_setting(&self.namespace.active_branch_setting, log.active_branch())
            .map_err(session_store_error)?;
        release_write(&transaction, guard)?;
        transaction.commit().map_err(session_store_error)?;
        let session = guard.session.clone();
        self.heads.insert(session.clone(), active_head);
        if let Some((metadata, metadata_head)) = metadata.zip(metadata_head) {
            self.metadata.entries.insert(session.clone(), metadata);
            self.metadata.heads.insert(session.clone(), metadata_head);
            if let Some(pending) = &self.pending_metadata
                && pending.session_id == session
            {
                self.pending_metadata = None;
            }
        }
        self.write_guard = None;
        Ok(())
    }
}

struct PendingAppend {
    persisted_boundary: usize,
}

/// Checks the transcript's pending event against the write's reservation.
///
/// The reserved id is the only thing that ties the transcript to the store:
/// a transcript whose persisted count drifted would allocate a different id
/// and be rejected here.
fn pending_event(
    guard: &SessionWriteGuard,
    log: &SessionTranscript,
) -> Result<PendingAppend, SessionError> {
    if guard.session != log.active_branch() {
        return Err(SessionError::lease_held(
            "session persist branch does not match its write guard",
        ));
    }
    if log.persisted_event_count() < persisted_event_count(guard.reserved_high_water)? {
        return Err(SessionError::corrupt(
            "session log predates the write reservation",
        ));
    }
    let pending_event = match log.pending() {
        [] => None,
        [event] => Some(event.id),
        [_first, _second, ..] => {
            return Err(SessionError::corrupt(
                "one session write cannot append multiple transcript events",
            ));
        }
    };
    if pending_event != guard.reserved_event {
        return Err(SessionError::corrupt(
            "pending session event does not match the write reservation",
        ));
    }
    let persisted_boundary = match guard.reserved_event {
        Some(event) => event_position(event)?,
        None => guard.reserved_high_water,
    };
    Ok(PendingAppend { persisted_boundary })
}

fn check_reserved_high_water(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
    reserved_high_water: usize,
) -> Result<(), SessionError> {
    let stored = transaction
        .setting(&namespace.event_high_water)
        .map_err(session_store_error)?;
    let Some(stored) = stored else {
        return Err(SessionError::corrupt(
            "workspace event high-water is missing",
        ));
    };
    if parse_event_high_water(&stored)? < reserved_high_water {
        return Err(SessionError::corrupt(
            "workspace event high-water moved behind an active reservation",
        ));
    }
    Ok(())
}

fn put_pending_events(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
    root: &ObjectId,
    pending: &[TranscriptEntry],
    persisted_boundary: usize,
) -> Result<Vec<ObjectId>, SessionError> {
    let mut event_ids = Vec::new();
    for event in pending {
        let parent = parent_object_id(
            transaction,
            &namespace.event_index,
            event.parent,
            persisted_boundary,
            &event_ids,
            root,
        )?;
        event_ids.push(put_transcript_event(transaction, event, parent)?);
    }
    Ok(event_ids)
}

/// Stores one transcript event with exact provenance for its journal.
fn put_transcript_event(
    transaction: &StoreTransaction<'_>,
    event: &TranscriptEntry,
    parent: ObjectId,
) -> Result<ObjectId, SessionError> {
    let input = put_typed(transaction, SESSION_INPUT, &event.input, Vec::new())?;
    let mut outputs = Vec::new();
    for output in &event.output {
        outputs.push(put_typed(transaction, REPL_OUTPUT, output, Vec::new())?);
    }
    let mut encoder = JournalEncoder::new();
    for event in &event.agent_events {
        encoder.put_event(transaction, event, Provenance::Record)?;
    }
    let manifest = EventManifest {
        id: event.id,
        parent: event.parent.map(|_id| parent),
        turn: event.turn,
        input,
        output: outputs,
        journal: encoder.journal().to_vec(),
    };
    let links = manifest.links();
    let event_id = put_typed(transaction, EVENT, &manifest, links.clone())?;
    let derivation = Derivation::new(
        SESSION_APPEND_PRODUCER,
        event_id.clone(),
        links,
        &serde_json::json!({"turn": event.turn}),
    )
    .map_err(session_store_error)?;
    transaction
        .put_derivation(&derivation)
        .map_err(session_store_error)?;
    Ok(event_id)
}

fn advance_branch_head(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
    root: &ObjectId,
    guard: &SessionWriteGuard,
    log: &SessionTranscript,
    persisted_boundary: usize,
    event_ids: &[ObjectId],
) -> Result<ObjectId, SessionError> {
    let Some(active_head) = log.branches().get(&guard.session) else {
        return Err(SessionError::corrupt(
            "guarded session branch is missing from the log",
        ));
    };
    let active_head = parent_object_id(
        transaction,
        &namespace.event_index,
        *active_head,
        persisted_boundary,
        event_ids,
        root,
    )?;
    if !guard.branch_exists || active_head != guard.base_head {
        let expected = guard.branch_exists.then_some(&guard.base_head);
        transaction
            .move_ref(
                &namespace.branch_ref(&guard.session),
                expected,
                &active_head,
            )
            .map_err(session_store_error)?;
    }
    Ok(active_head)
}

fn put_session_metadata(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
    expected: Option<&ObjectId>,
    session: &str,
    metadata: &SessionMetadata,
) -> Result<ObjectId, SessionError> {
    let id = put_typed(transaction, METADATA, metadata, Vec::new())?;
    if expected != Some(&id) {
        transaction
            .move_ref(&namespace.metadata_ref(session), expected, &id)
            .map_err(session_store_error)?;
    }
    Ok(id)
}

/// Drops the checkpoint and lease refs of a finished write, refusing when a
/// checkpoint this writer never made has appeared.
fn release_write(
    transaction: &StoreTransaction<'_>,
    guard: &SessionWriteGuard,
) -> Result<(), SessionError> {
    let stored_checkpoint = transaction
        .ref_target(&guard.checkpoint_ref)
        .map_err(session_store_error)?;
    if stored_checkpoint != guard.checkpoint_object {
        return Err(SessionError::conflict(
            "runtime checkpoint changed before the final session append",
        ));
    }
    if let Some(checkpoint) = &guard.checkpoint_object {
        transaction
            .delete_ref(&guard.checkpoint_ref, checkpoint)
            .map_err(session_store_error)?;
    }
    transaction
        .delete_ref(&guard.lease_ref, &guard.lease_object)
        .map_err(session_store_error)
}

fn validate_persisted_event(
    store: &ContentStore,
    namespace: &SessionNamespace,
    event: TranscriptEventId,
) -> Result<(), SessionError> {
    let position = event_position(event)?;
    if position >= load_event_high_water(store, namespace)? {
        return Err(SessionError::corrupt(format!(
            "session event {} is not persisted",
            event.0
        )));
    }
    Ok(())
}
