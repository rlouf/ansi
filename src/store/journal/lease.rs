//! Serializes writers per session and keeps an in-flight write recoverable.
//!
//! A write holds two things: a process-local file lock, which stops two
//! writers in the same host racing, and a durable lease ref, which tells a
//! later process that a write was abandoned and what it reserved. Runtime
//! checkpoints hang off the lease so recovery can replay the event tail on
//! top of the exact branch head the write started from.

use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::identity::IdentityHasher;
use crate::runtime::journal::{RuntimeCheckpoint, SessionEvent};
use crate::store::content::{ContentStore, ObjectId, StoreTransaction};
use crate::transcript::{SessionError, SessionInput, TranscriptEventId};

use super::codec::{get_typed, get_typed_from_transaction, put_typed, session_store_error};
use super::events::{JournalEncoder, Provenance, get_journal_events};
use super::schema::{
    DEFAULT_BRANCH, RUNTIME_CHECKPOINT, RuntimeCheckpointManifest, SessionNamespace,
    SessionWriterLeaseManifest, WRITER_LEASE,
};
use super::{
    ContentSessionStore, RecoveredSessionWrite, SessionWriteReservation, parse_event_high_water,
};

const LEASE_ID_DOMAIN: &str = "ansi 2026-08 session writer lease";

static LEASE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Identifies one writer for the life of one write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LeaseId(String);

impl LeaseId {
    fn new() -> Self {
        let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos(),
            Err(_error) => 0,
        };
        let nonce = LEASE_NONCE.fetch_add(1, AtomicOrdering::Relaxed);
        let identity = format!("{nanos}:{}:{nonce}", std::process::id());
        let mut hasher = IdentityHasher::new(LEASE_ID_DOMAIN);
        hasher.text(&identity);
        Self(hasher.finish_hex())
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    /// Rejects owners that could not have been produced by `new`, since the
    /// owner is spliced into ref names.
    pub(super) fn validate(&self) -> Result<(), SessionError> {
        if self.0.len() != 64 {
            return Err(SessionError::corrupt(
                "session writer lease owner is invalid",
            ));
        }
        for byte in self.0.bytes() {
            if !byte.is_ascii_hexdigit() {
                return Err(SessionError::corrupt(
                    "session writer lease owner is invalid",
                ));
            }
        }
        Ok(())
    }
}

pub(super) struct SessionLock(File);

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _unlock_result = fs2::FileExt::unlock(&self.0);
    }
}

/// Everything one write needs to checkpoint, append, and release itself.
pub(super) struct SessionWriteGuard {
    pub(super) owner: LeaseId,
    pub(super) session: String,
    pub(super) base_head: ObjectId,
    pub(super) branch_exists: bool,
    pub(super) reserved_event: Option<TranscriptEventId>,
    /// The workspace high-water after this write's reservation; parents at
    /// or beyond it belong to the pending event rather than the index.
    pub(super) reserved_high_water: usize,
    pub(super) lease_ref: String,
    pub(super) lease_object: ObjectId,
    pub(super) checkpoint_ref: String,
    pub(super) checkpoint_object: Option<ObjectId>,
    pub(super) checkpoint_base_cursor: Option<usize>,
    pub(super) input: Option<SessionInput>,
    pub(super) turn: Option<u64>,
    /// Journal objects already stored by earlier checkpoints of this write.
    pub(super) encoder: JournalEncoder,
    _lock: SessionLock,
}

impl SessionWriteGuard {
    pub(super) fn manifest(&self) -> SessionWriterLeaseManifest {
        SessionWriterLeaseManifest {
            owner: self.owner.clone(),
            session: self.session.clone(),
            base_head: self.base_head.clone(),
            branch_exists: self.branch_exists,
            reserved_event: self.reserved_event,
        }
    }
}

fn lock_directory(store_path: &Path) -> Result<std::path::PathBuf, SessionError> {
    let parent = store_path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = store_path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("sessions.sqlite"))
        .to_string_lossy();
    let directory = parent.join(format!(".{file_name}.locks"));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(&directory).map_err(|error| {
        SessionError::io(format!(
            "could not create session lock directory {}: {error}",
            directory.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
            SessionError::io(format!(
                "could not secure session lock directory {}: {error}",
                directory.display()
            ))
        })?;
    }
    Ok(directory)
}

pub(super) fn acquire_session_lock(
    store_path: &Path,
    namespace: &SessionNamespace,
    session: &str,
) -> Result<SessionLock, SessionError> {
    let directory = lock_directory(store_path)?;
    let mut hasher = IdentityHasher::new(LEASE_ID_DOMAIN);
    hasher
        .bytes(namespace.workspace_root.as_os_str().as_encoded_bytes())
        .text(session);
    let name = hasher.finish_hex();
    let path = directory.join(format!("{name}.lock"));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let lock = options.open(&path).map_err(|error| {
        SessionError::io(format!(
            "could not open session lock {}: {error}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        lock.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| {
                SessionError::io(format!(
                    "could not secure session lock {}: {error}",
                    path.display()
                ))
            })?;
    }
    if let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Err(SessionError::lease_held(format!(
                "session {session} is already in use by another writer"
            )));
        }
        return Err(SessionError::io(format!(
            "could not lock session {}: {error}",
            path.display()
        )));
    }
    Ok(SessionLock(lock))
}

/// Confirms inside a write transaction that the lease still belongs to this
/// writer and the branch has not moved under it.
pub(super) fn validate_writer_lease(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
    lease_ref: &str,
    lease_object: &ObjectId,
    expected: &SessionWriterLeaseManifest,
) -> Result<(), SessionError> {
    let stored_lease = transaction
        .ref_target(lease_ref)
        .map_err(session_store_error)?;
    if stored_lease.as_ref() != Some(lease_object) {
        return Err(SessionError::conflict(
            "session writer lease changed concurrently",
        ));
    }
    let stored = get_typed_from_transaction::<SessionWriterLeaseManifest>(
        transaction,
        lease_object,
        WRITER_LEASE,
    )?;
    if stored != *expected {
        return Err(SessionError::conflict(
            "session writer lease manifest changed",
        ));
    }
    let branch_head = transaction
        .ref_target(&namespace.branch_ref(&expected.session))
        .map_err(session_store_error)?;
    let expected_head = expected.branch_exists.then_some(&expected.base_head);
    if branch_head.as_ref() != expected_head {
        return Err(SessionError::lease_held(
            "session branch moved after its writer lease was acquired",
        ));
    }
    Ok(())
}

struct EventReservation {
    high_water: usize,
    event: Option<TranscriptEventId>,
}

/// Takes the next workspace-wide event position when the write will append.
fn reserve_event(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
    appends: bool,
) -> Result<EventReservation, SessionError> {
    let stored = transaction
        .setting(&namespace.event_high_water)
        .map_err(session_store_error)?;
    let Some(stored) = stored else {
        return Err(SessionError::corrupt(
            "workspace event high-water is missing",
        ));
    };
    let stored = parse_event_high_water(&stored)?;
    if !appends {
        return Ok(EventReservation {
            high_water: stored,
            event: None,
        });
    }
    let high_water = stored
        .checked_add(1)
        .ok_or_else(|| SessionError::invalid("too many session events"))?;
    let id = u64::try_from(high_water)
        .map_err(|error| SessionError::invalid(format!("too many session events: {error}")))?;
    Ok(EventReservation {
        high_water,
        event: Some(TranscriptEventId(id)),
    })
}

fn ensure_session_writable(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
    session: &str,
    expected_head: Option<&ObjectId>,
) -> Result<(), SessionError> {
    let actual = transaction
        .ref_target(&namespace.branch_ref(session))
        .map_err(session_store_error)?;
    if actual.as_ref() != expected_head {
        return Err(SessionError::conflict(format!(
            "session {session} moved concurrently; reopen the session"
        )));
    }
    let active_lease = transaction
        .ref_target(&namespace.writer_ref(session))
        .map_err(session_store_error)?;
    if active_lease.is_some() {
        return Err(SessionError::lease_held(format!(
            "session {session} has an abandoned writer lease that must be recovered"
        )));
    }
    Ok(())
}

struct AbandonedLease {
    lease_ref: String,
    lease_object: ObjectId,
    manifest: SessionWriterLeaseManifest,
}

struct AbandonedCheckpoint {
    checkpoint_ref: String,
    object: ObjectId,
    manifest: RuntimeCheckpointManifest,
    events: Vec<SessionEvent>,
    encoder: JournalEncoder,
}

enum AbandonedWrite {
    Clean,
    LeaseOnly(AbandonedLease),
    Checkpointed(AbandonedLease, Box<AbandonedCheckpoint>),
}

fn inspect_abandoned_lease(
    store: &ContentStore,
    namespace: &SessionNamespace,
    session: &str,
    lease_object: ObjectId,
) -> Result<AbandonedLease, SessionError> {
    let lease_ref = namespace.writer_ref(session);
    let manifest = get_typed::<SessionWriterLeaseManifest>(store, &lease_object, WRITER_LEASE)?;
    manifest.owner.validate()?;
    if manifest.session != session {
        return Err(SessionError::corrupt(
            "session writer lease ref does not match its manifest",
        ));
    }
    let branch_head = store
        .ref_target(&namespace.branch_ref(session))
        .map_err(session_store_error)?;
    let expected_head = manifest.branch_exists.then_some(&manifest.base_head);
    if branch_head.as_ref() != expected_head {
        return Err(SessionError::lease_held(
            "abandoned session writer base head does not match the branch",
        ));
    }
    Ok(AbandonedLease {
        lease_ref,
        lease_object,
        manifest,
    })
}

fn inspect_abandoned_checkpoint(
    store: &ContentStore,
    namespace: &SessionNamespace,
    session: &str,
    lease: &AbandonedLease,
    checkpoints: Vec<(String, ObjectId)>,
) -> Result<AbandonedCheckpoint, SessionError> {
    let checkpoint_ref = namespace.checkpoint_ref(session, &lease.manifest.owner);
    let [(stored_checkpoint_ref, object)] = checkpoints.as_slice() else {
        return Err(SessionError::corrupt(
            "multiple runtime checkpoints require manual repair",
        ));
    };
    if stored_checkpoint_ref != &checkpoint_ref {
        return Err(SessionError::lease_held(
            "runtime checkpoint owner does not match the session writer lease",
        ));
    }
    let manifest = get_typed::<RuntimeCheckpointManifest>(store, object, RUNTIME_CHECKPOINT)?;
    if manifest.owner != lease.manifest.owner || manifest.branch_head != lease.manifest.base_head {
        return Err(SessionError::lease_held(
            "runtime checkpoint does not match its session writer lease",
        ));
    }
    let events = get_journal_events(store, &manifest.journal)?;
    let encoder = JournalEncoder::resume(store, manifest.journal.clone())?;
    Ok(AbandonedCheckpoint {
        checkpoint_ref,
        object: object.clone(),
        manifest,
        events,
        encoder,
    })
}

/// Reads the lease and checkpoint state of one session under one snapshot.
fn inspect_abandoned_write(
    store: &ContentStore,
    namespace: &SessionNamespace,
    session: &str,
) -> Result<AbandonedWrite, SessionError> {
    let lease_object = store
        .ref_target(&namespace.writer_ref(session))
        .map_err(session_store_error)?;
    let checkpoints = store
        .refs(&namespace.session_checkpoint_prefix(session))
        .map_err(session_store_error)?;
    let Some(lease_object) = lease_object else {
        if checkpoints.is_empty() {
            return Ok(AbandonedWrite::Clean);
        }
        return Err(SessionError::lease_held(
            "runtime checkpoint exists without a session writer lease",
        ));
    };
    let lease = inspect_abandoned_lease(store, namespace, session, lease_object)?;
    if checkpoints.is_empty() {
        return Ok(AbandonedWrite::LeaseOnly(lease));
    }
    let checkpoint = inspect_abandoned_checkpoint(store, namespace, session, &lease, checkpoints)?;
    Ok(AbandonedWrite::Checkpointed(lease, Box::new(checkpoint)))
}

impl ContentSessionStore {
    pub(crate) fn begin_write(
        &mut self,
        session: &str,
        input: Option<SessionInput>,
        turn: Option<u64>,
    ) -> Result<SessionWriteReservation, SessionError> {
        if self.write_guard.is_some() {
            return Err(SessionError::lease_held(
                "a session write is already active and must be retried or recovered",
            ));
        }
        let lock = acquire_session_lock(&self.path, &self.namespace, session)?;
        let expected = self.heads.get(session).cloned();
        let branch_exists = expected.is_some();
        let base_head = expected.clone().unwrap_or_else(|| self.root.clone());
        let owner = LeaseId::new();
        let lease_ref = self.namespace.writer_ref(session);
        let checkpoint_ref = self.namespace.checkpoint_ref(session, &owner);
        let transaction = self.store.transaction().map_err(session_store_error)?;
        let reservation = reserve_event(&transaction, &self.namespace, input.is_some())?;
        ensure_session_writable(&transaction, &self.namespace, session, expected.as_ref())?;
        let manifest = SessionWriterLeaseManifest {
            owner: owner.clone(),
            session: session.to_owned(),
            base_head: base_head.clone(),
            branch_exists,
            reserved_event: reservation.event,
        };
        let lease_object = put_typed(
            &transaction,
            WRITER_LEASE,
            &manifest,
            vec![base_head.clone()],
        )?;
        transaction
            .move_ref(&lease_ref, None, &lease_object)
            .map_err(session_store_error)?;
        let active = transaction
            .setting(&self.namespace.active_branch_setting)
            .map_err(session_store_error)?;
        if active.is_none() {
            transaction
                .set_setting(&self.namespace.active_branch_setting, session)
                .map_err(session_store_error)?;
        }
        transaction
            .set_setting(
                &self.namespace.event_high_water,
                &reservation.high_water.to_string(),
            )
            .map_err(session_store_error)?;
        transaction.commit().map_err(session_store_error)?;
        self.write_guard = Some(SessionWriteGuard {
            owner,
            session: session.to_owned(),
            base_head,
            branch_exists,
            reserved_event: reservation.event,
            reserved_high_water: reservation.high_water,
            lease_ref,
            lease_object,
            checkpoint_ref,
            checkpoint_object: None,
            checkpoint_base_cursor: None,
            input,
            turn,
            encoder: JournalEncoder::new(),
            _lock: lock,
        });
        let event_high_water = u64::try_from(reservation.high_water)
            .map_err(|error| SessionError::invalid(format!("too many session events: {error}")))?;
        Ok(SessionWriteReservation {
            event: reservation.event,
            event_high_water,
        })
    }

    pub(crate) fn recover_abandoned_write(
        &mut self,
        session: &str,
    ) -> Result<Option<RecoveredSessionWrite>, SessionError> {
        if self.write_guard.is_some() {
            return Err(SessionError::lease_held(
                "a session write is already active",
            ));
        }
        let abandoned = {
            let snapshot = self.store.snapshot().map_err(session_store_error)?;
            inspect_abandoned_write(&snapshot, &self.namespace, session)?
        };
        match abandoned {
            AbandonedWrite::Clean => Ok(None),
            AbandonedWrite::LeaseOnly(lease) => {
                let lock = acquire_session_lock(&self.path, &self.namespace, session)?;
                self.release_abandoned_lease(&lease)?;
                drop(lock);
                Ok(None)
            }
            AbandonedWrite::Checkpointed(lease, checkpoint) => {
                let lock = acquire_session_lock(&self.path, &self.namespace, session)?;
                Ok(Some(self.resume_write(
                    session,
                    lease,
                    *checkpoint,
                    lock,
                )?))
            }
        }
    }

    /// Clears a lease that reserved an event but never checkpointed; the
    /// reserved position stays unused, which the index tolerates.
    fn release_abandoned_lease(&mut self, lease: &AbandonedLease) -> Result<(), SessionError> {
        let transaction = self.store.transaction().map_err(session_store_error)?;
        validate_writer_lease(
            &transaction,
            &self.namespace,
            &lease.lease_ref,
            &lease.lease_object,
            &lease.manifest,
        )?;
        transaction
            .delete_ref(&lease.lease_ref, &lease.lease_object)
            .map_err(session_store_error)?;
        transaction.commit().map_err(session_store_error)
    }

    fn resume_write(
        &mut self,
        session: &str,
        lease: AbandonedLease,
        checkpoint: AbandonedCheckpoint,
        lock: SessionLock,
    ) -> Result<RecoveredSessionWrite, SessionError> {
        let AbandonedLease {
            lease_ref,
            lease_object,
            manifest,
        } = lease;
        let SessionWriterLeaseManifest {
            owner,
            session: _session,
            base_head,
            branch_exists,
            reserved_event,
        } = manifest;
        let Some(event_id) = reserved_event else {
            return Err(SessionError::lease_held(
                "recoverable session writer lease must reserve one transcript event",
            ));
        };
        let reserved_high_water = usize::try_from(event_id.0)
            .map_err(|error| SessionError::invalid(format!("too many session events: {error}")))?;
        let AbandonedCheckpoint {
            checkpoint_ref,
            object,
            manifest,
            events,
            encoder,
        } = checkpoint;
        let RuntimeCheckpointManifest {
            owner: _owner,
            branch_head: _branch_head,
            base_cursor,
            input,
            turn,
            journal: _journal,
        } = manifest;
        self.write_guard = Some(SessionWriteGuard {
            owner,
            session: session.to_owned(),
            base_head,
            branch_exists,
            reserved_event: Some(event_id),
            reserved_high_water,
            lease_ref,
            lease_object,
            checkpoint_ref,
            checkpoint_object: Some(object),
            checkpoint_base_cursor: Some(base_cursor),
            input: Some(input.clone()),
            turn,
            encoder,
            _lock: lock,
        });
        Ok(RecoveredSessionWrite {
            session: session.to_owned(),
            base_cursor,
            input,
            turn,
            events,
            event_id,
        })
    }

    /// Stores the cumulative event tail of the active write.
    ///
    /// Only events after the last checkpoint are encoded; earlier ones are
    /// referenced by the ids the guard kept, so a long tool loop stays linear
    /// in the number of events rather than quadratic.
    pub(crate) fn checkpoint(
        &mut self,
        session: &str,
        checkpoint: &RuntimeCheckpoint,
    ) -> Result<(), SessionError> {
        let Some(guard) = self.write_guard.as_mut() else {
            return Err(SessionError::lease_held(
                "runtime checkpoint has no session write guard",
            ));
        };
        if guard.session != session {
            return Err(SessionError::lease_held(
                "runtime checkpoint session does not match its write guard",
            ));
        }
        let Some(input) = guard.input.clone() else {
            return Err(SessionError::corrupt(
                "runtime checkpoint write has no operation input",
            ));
        };
        if let Some(base_cursor) = guard.checkpoint_base_cursor
            && base_cursor != checkpoint.base_cursor()
        {
            return Err(SessionError::conflict(
                "runtime checkpoint base cursor changed during one write",
            ));
        }
        let expected_lease = guard.manifest();
        let transaction = self.store.transaction().map_err(session_store_error)?;
        validate_writer_lease(
            &transaction,
            &self.namespace,
            &guard.lease_ref,
            &guard.lease_object,
            &expected_lease,
        )?;
        let stored_checkpoint = transaction
            .ref_target(&guard.checkpoint_ref)
            .map_err(session_store_error)?;
        if stored_checkpoint != guard.checkpoint_object {
            return Err(SessionError::conflict(
                "runtime checkpoint changed concurrently during one write",
            ));
        }
        let mut encoder = guard.encoder.clone();
        let Some(suffix) = checkpoint.events().get(encoder.journal().len()..) else {
            return Err(SessionError::conflict(
                "runtime checkpoint dropped events an earlier checkpoint stored",
            ));
        };
        for event in suffix {
            encoder.put_event(&transaction, event, Provenance::Skip)?;
        }
        let manifest = RuntimeCheckpointManifest {
            owner: guard.owner.clone(),
            branch_head: guard.base_head.clone(),
            base_cursor: checkpoint.base_cursor(),
            input,
            turn: guard.turn,
            journal: encoder.journal().to_vec(),
        };
        let object = put_typed(
            &transaction,
            RUNTIME_CHECKPOINT,
            &manifest,
            manifest.links(),
        )?;
        transaction
            .move_ref(
                &guard.checkpoint_ref,
                guard.checkpoint_object.as_ref(),
                &object,
            )
            .map_err(session_store_error)?;
        transaction.commit().map_err(session_store_error)?;
        guard.encoder = encoder;
        guard.checkpoint_object = Some(object);
        guard.checkpoint_base_cursor = Some(checkpoint.base_cursor());
        Ok(())
    }

    #[cfg(feature = "terminal")]
    /// Returns the checkpointed event tail of a session, if a write left one.
    pub(crate) fn checkpoints(&self, session: &str) -> Result<Vec<SessionEvent>, SessionError> {
        let prefix = self.namespace.session_checkpoint_prefix(session);
        let snapshot = self.store.snapshot().map_err(session_store_error)?;
        let refs = snapshot.refs(&prefix).map_err(session_store_error)?;
        if refs.len() > 1 {
            return Err(SessionError::corrupt(
                "multiple runtime checkpoints require manual repair",
            ));
        }
        let Some((name, id)) = refs.first() else {
            return Ok(Vec::new());
        };
        let manifest = get_typed::<RuntimeCheckpointManifest>(&snapshot, id, RUNTIME_CHECKPOINT)?;
        manifest.owner.validate()?;
        let expected = self.namespace.checkpoint_ref(session, &manifest.owner);
        if name != &expected {
            return Err(SessionError::corrupt(
                "runtime checkpoint ref does not match its manifest owner",
            ));
        }
        get_journal_events(&snapshot, &manifest.journal)
    }
}

/// Reads the durable active-branch selection, defaulting to the first branch
/// a workspace ever gets.
pub(super) fn active_branch_setting(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<String, SessionError> {
    let active = store
        .setting(&namespace.active_branch_setting)
        .map_err(session_store_error)?;
    Ok(active.unwrap_or_else(|| DEFAULT_BRANCH.to_owned()))
}
