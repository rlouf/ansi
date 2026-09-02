use std::cell::Cell;
use std::path::PathBuf;

use crate::effect::{EffectEvent, EffectId, EffectOutcome, EffectTarget, RetryPolicy};
use crate::provider::conversation::{
    AssistantMessage, Conversation, ConversationMessage, UserMessage,
};
use crate::provider::model::{
    ModelOutput, ModelRequest, ModelRequestMetadata, ModelRequestMode, Prompt,
    ProviderResponseArtifact,
};
use crate::runtime::agent::AgentState;
use crate::runtime::context::ContextTransform;
use crate::runtime::journal::{ProjectionFact, RuntimeCheckpoint, SessionEvent};
use crate::runtime::trajectory::{
    ModelAttempt, ModelOutputRecord, ModelResponse, ResponseProjection,
};
use crate::semantic::action::{Action, Bash};
use crate::semantic::domain::derive_action_domain;
use crate::semantic::knowledge::KnowledgeState;
use crate::store::content::ContentStore;
use crate::store::content::tests::{object_reads_for_kind, reset_object_read_metrics};
use crate::surface::compiler::SchemaConstraintMode;
use crate::transcript::{SessionError, SessionInput, SessionTranscript, TranscriptEventId};

use super::codec::{get_typed, put_typed};
use super::lineage::{get_event_manifest, indexed_event_object, load_event_lineage_journal_ids};
use super::provenance::put_context_transform;
use super::schema::{
    EVENT, FORMAT_USER_VERSION, JOURNAL_EVENT, RUNTIME_CHECKPOINT, RuntimeCheckpointManifest,
    SessionNamespace,
};
use super::{
    ContentSessionStore, delete_session, inspect_session, list_sessions, load_event_high_water,
    prune_store, rebuild_store, rename_session, verify_store,
};

thread_local! {
    static REPLAY_LIVE_JOURNALS: Cell<usize> = const { Cell::new(0) };
    static REPLAY_PEAK_JOURNALS: Cell<usize> = const { Cell::new(0) };
    static REPLAY_HYDRATED_JOURNALS: Cell<usize> = const { Cell::new(0) };
}

/// Counts how many hydrated journals are alive at once, proving replay
/// streams one journal at a time instead of loading a lineage up front.
pub(super) struct ReplayJournalGuard;

impl ReplayJournalGuard {
    pub(super) fn begin() -> Self {
        REPLAY_HYDRATED_JOURNALS.set(REPLAY_HYDRATED_JOURNALS.get().saturating_add(1));
        let live = REPLAY_LIVE_JOURNALS.get().saturating_add(1);
        REPLAY_LIVE_JOURNALS.set(live);
        REPLAY_PEAK_JOURNALS.set(REPLAY_PEAK_JOURNALS.get().max(live));
        Self
    }
}

impl Drop for ReplayJournalGuard {
    fn drop(&mut self) {
        REPLAY_LIVE_JOURNALS.set(REPLAY_LIVE_JOURNALS.get().saturating_sub(1));
    }
}

fn reset_replay_journal_metrics() {
    REPLAY_LIVE_JOURNALS.set(0);
    REPLAY_PEAK_JOURNALS.set(0);
    REPLAY_HYDRATED_JOURNALS.set(0);
}

fn replay_journal_metrics() -> (usize, usize, usize) {
    (
        REPLAY_LIVE_JOURNALS.get(),
        REPLAY_PEAK_JOURNALS.get(),
        REPLAY_HYDRATED_JOURNALS.get(),
    )
}

impl ContentSessionStore {
    fn replay_lineage<E>(
        &self,
        head: Option<TranscriptEventId>,
        mut apply: impl FnMut(&[SessionEvent]) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<SessionError>,
    {
        let Some(head) = head else {
            return Ok(());
        };
        let snapshot = self.store.snapshot().map_err(super::session_store_error)?;
        super::validate_persisted_event(&snapshot, &self.namespace, head)?;
        let head = indexed_event_object(&snapshot, &self.namespace.event_index, head)?;
        let journals = load_event_lineage_journal_ids(
            &snapshot,
            &self.namespace.event_index,
            &head,
            &self.root,
        )?;
        for journal in &journals {
            let events = super::get_journal_events(&snapshot, journal)?;
            let _live = ReplayJournalGuard::begin();
            apply(&events)?;
        }
        Ok(())
    }

    fn event_high_water(&self) -> usize {
        load_event_high_water(&self.store, &self.namespace).unwrap()
    }
}

fn scratch() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("sessions.sqlite");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    (root, path, workspace)
}

fn persist_transcript(store: &mut ContentSessionStore, log: &mut SessionTranscript) {
    if store.write_guard.is_none() {
        let event = log.pending().first();
        let input = event.map(|event| event.input.clone());
        let turn = event.and_then(|event| event.turn);
        let reservation = store.begin_write(log.active_branch(), input, turn).unwrap();
        log.set_persisted_event_count(reservation.event_high_water);
    }
    store.persist(log).unwrap();
}

fn user_message(text: &str) -> SessionEvent {
    SessionEvent::MessageAppended(ConversationMessage::User(UserMessage::new(text)))
}

fn model_round() -> (ModelAttempt, ModelOutputRecord, ModelResponse) {
    let conversation = Conversation::new("hello").unwrap();
    let prompt = Prompt::new("system marker", conversation, Vec::new());
    let request = ModelRequest::new(
        ModelRequestMetadata::new("test", "model", serde_json::json!({"exact": true})),
        ModelRequestMode::Complete,
        prompt,
        serde_json::json!({"wire": "payload"}),
    );
    let attempt = ModelAttempt::new(
        1,
        1,
        derive_action_domain(&KnowledgeState::new()),
        SchemaConstraintMode::Baseline,
        None,
        Vec::new(),
        request,
    );
    let output = ModelOutputRecord::new(
        attempt.id().clone(),
        ModelOutput {
            message: AssistantMessage::text("done"),
            usage: None,
            timing: None,
            provider_response: Some(ProviderResponseArtifact::new(
                "test",
                serde_json::json!({"heavy": "provider document"}),
                Some("request-1".to_owned()),
            )),
        },
    );
    let response = ModelResponse {
        attempt_id: attempt.id().clone(),
        output_id: output.id().clone(),
        message: output.message.clone(),
        projection: ResponseProjection::Identity,
    };
    (attempt, output, response)
}

fn recover_and_persist(path: &std::path::Path, workspace: &std::path::Path) -> Vec<SessionEvent> {
    let (mut store, mut log) = ContentSessionStore::open(path, workspace).unwrap();
    let recovered = store
        .recover_abandoned_write(log.active_branch())
        .unwrap()
        .unwrap();
    let events = recovered.events.clone();
    log.append_reserved(
        recovered.event_id,
        recovered.input,
        Vec::new(),
        recovered.events,
        recovered.turn,
    );
    store.persist(&log).unwrap();
    events
}

#[test]
fn new_workspace_uses_the_v6_root_and_zero_event_high_water() {
    let (_root, path, workspace) = scratch();

    let (store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();

    let manifest = store.store.get_object(&store.root).unwrap().unwrap();
    assert_eq!(manifest.schema(), "ansi.session_root.v6");
    let manifest = manifest.decode_cbor::<serde_json::Value>().unwrap();
    assert_eq!(manifest.get("version"), Some(&serde_json::json!(6)));
    assert_eq!(store.store.user_version().unwrap(), FORMAT_USER_VERSION);
    let connection = rusqlite::Connection::open(path).unwrap();
    let high_water = connection
        .query_row(
            "SELECT value FROM settings WHERE key LIKE '%.event_high_water'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    assert_eq!(high_water, "0");
}

#[test]
fn listing_an_older_store_reports_the_version_without_creating_tables() {
    let (_root, path, workspace) = scratch();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;
             INSERT INTO settings (key, value) VALUES ('ansi.session_store.version', '6');",
        )
        .unwrap();
    drop(connection);

    for error in [
        list_sessions(&path, &workspace).unwrap_err(),
        verify_store(&path).unwrap_err(),
        inspect_session(&path, &workspace, "main")
            .map(|_snapshot| ())
            .unwrap_err(),
        ContentSessionStore::open(&path, &workspace)
            .map(|_opened| ())
            .unwrap_err(),
    ] {
        let message = error.to_string();
        assert!(message.contains("version 6; expected 8"), "{message}");
        assert!(message.contains("--session-store"), "{message}");
    }
    let connection = rusqlite::Connection::open(&path).unwrap();
    let tables = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'objects'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
}

#[test]
fn header_version_alone_rejects_a_foreign_store() {
    let (_root, path, workspace) = scratch();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.pragma_update(None, "user_version", 3).unwrap();
    drop(connection);

    let error = list_sessions(&path, &workspace).unwrap_err();
    assert!(error.to_string().contains("version 3; expected 8"));
}

#[test]
fn cumulative_checkpoint_and_lease_clear_with_the_final_append() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let input = SessionInput::Text("hello".to_owned());
    let reservation = store
        .begin_write("main", Some(input.clone()), Some(1))
        .unwrap();
    log.set_persisted_event_count(reservation.event_high_water);
    let event = reservation.event.unwrap();
    let first = RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(1)]);
    store.checkpoint("main", &first).unwrap();
    let events = vec![
        SessionEvent::StepStarted(1),
        SessionEvent::StateChanged(AgentState::Running),
    ];
    let second = RuntimeCheckpoint::new(0, events.clone());
    store.checkpoint("main", &second).unwrap();

    let checkpoints = store
        .store
        .refs(&store.namespace.session_checkpoint_prefix("main"))
        .unwrap();
    assert_eq!(checkpoints.len(), 1);
    let manifest =
        get_typed::<RuntimeCheckpointManifest>(&store.store, &checkpoints[0].1, RUNTIME_CHECKPOINT)
            .unwrap();
    assert_eq!(manifest.journal.len(), 2);
    log.append_reserved(event, input, Vec::new(), events, Some(1));
    store.persist(&log).unwrap();

    assert!(
        store
            .store
            .refs(&store.namespace.writer_prefix)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .store
            .refs(&store.namespace.checkpoint_prefix)
            .unwrap()
            .is_empty()
    );
    assert!(store.write_guard.is_none());
}

#[test]
fn checkpoint_encodes_only_the_suffix_after_the_stored_prefix() {
    let (_root, path, workspace) = scratch();
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store
        .begin_write(
            "main",
            Some(SessionInput::Text("hello".to_owned())),
            Some(1),
        )
        .unwrap();
    store
        .checkpoint(
            "main",
            &RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(1)]),
        )
        .unwrap();
    let stored_prefix = store
        .write_guard
        .as_ref()
        .unwrap()
        .encoder
        .journal()
        .to_vec();
    let divergent = RuntimeCheckpoint::new(
        0,
        vec![
            SessionEvent::StepStarted(2),
            SessionEvent::StateChanged(AgentState::Running),
        ],
    );

    store.checkpoint("main", &divergent).unwrap();

    let journal = store
        .write_guard
        .as_ref()
        .unwrap()
        .encoder
        .journal()
        .to_vec();
    assert_eq!(journal.len(), 2);
    assert_eq!(journal[0], stored_prefix[0]);
    drop(store);
    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let recovered = store
        .recover_abandoned_write(log.active_branch())
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered.events,
        vec![
            SessionEvent::StepStarted(1),
            SessionEvent::StateChanged(AgentState::Running),
        ]
    );
}

#[test]
fn checkpoint_that_shrinks_the_stored_journal_is_rejected() {
    let (_root, path, workspace) = scratch();
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store
        .begin_write(
            "main",
            Some(SessionInput::Text("hello".to_owned())),
            Some(1),
        )
        .unwrap();
    store
        .checkpoint(
            "main",
            &RuntimeCheckpoint::new(
                0,
                vec![
                    SessionEvent::StepStarted(1),
                    SessionEvent::StateChanged(AgentState::Running),
                ],
            ),
        )
        .unwrap();

    let error = store
        .checkpoint(
            "main",
            &RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(1)]),
        )
        .unwrap_err();

    assert!(error.to_string().contains("dropped events"));
    assert_eq!(
        store.write_guard.as_ref().unwrap().encoder.journal().len(),
        2
    );
}

#[test]
fn recovery_replays_a_response_checkpointed_after_its_attempt_and_output() {
    let (_root, path, workspace) = scratch();
    let (attempt, output, response) = model_round();
    let mut events = vec![
        user_message("hello"),
        SessionEvent::StateChanged(AgentState::Running),
        SessionEvent::StepStarted(1),
        SessionEvent::ModelAttemptPrepared(attempt),
        SessionEvent::ModelOutputReceived(output),
    ];
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store
        .begin_write(
            "main",
            Some(SessionInput::Text("hello".to_owned())),
            Some(1),
        )
        .unwrap();
    store
        .checkpoint("main", &RuntimeCheckpoint::new(0, events.clone()))
        .unwrap();
    events.push(SessionEvent::ModelResponded(response));
    events.push(SessionEvent::StateChanged(AgentState::AwaitingUser));
    store
        .checkpoint("main", &RuntimeCheckpoint::new(0, events.clone()))
        .unwrap();
    drop(store);

    let recovered = recover_and_persist(&path, &workspace);

    assert_eq!(recovered, events);
    let report = verify_store(&path).unwrap();
    assert_eq!(report.sessions, 1);
    let (store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert_eq!(log.active_head(), Some(TranscriptEventId(1)));
    assert_eq!(
        store.load_entry_events(TranscriptEventId(1)).unwrap(),
        events
    );
}

#[test]
fn recovery_replays_an_effect_whose_terminal_state_crossed_a_checkpoint() {
    let (_root, path, workspace) = scratch();
    let id = EffectId::user_action(1);
    let mut events = vec![
        user_message("hello"),
        SessionEvent::StateChanged(AgentState::Running),
        SessionEvent::StepStarted(1),
        SessionEvent::EffectRecorded(EffectEvent::Planned {
            id: id.clone(),
            target: EffectTarget::Action(Action::Bash(Bash {
                command: "true".to_owned(),
                timeout_millis: None,
            })),
            retry_policy: RetryPolicy::Unsafe,
        }),
        SessionEvent::EffectRecorded(EffectEvent::Started { id: id.clone() }),
    ];
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store
        .begin_write(
            "main",
            Some(SessionInput::Text("hello".to_owned())),
            Some(1),
        )
        .unwrap();
    store
        .checkpoint("main", &RuntimeCheckpoint::new(0, events.clone()))
        .unwrap();
    drop(store);

    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let recovered = store
        .recover_abandoned_write(log.active_branch())
        .unwrap()
        .unwrap();
    assert_eq!(recovered.events, events);
    events.push(SessionEvent::EffectRecorded(EffectEvent::Completed {
        id,
        outcome: EffectOutcome::Observations(Vec::new()),
    }));
    events.push(SessionEvent::StateChanged(AgentState::AwaitingUser));
    store
        .checkpoint("main", &RuntimeCheckpoint::new(0, events.clone()))
        .unwrap();
    drop(store);

    let recovered = recover_and_persist(&path, &workspace);

    assert_eq!(recovered, events);
    verify_store(&path).unwrap();
    let (store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let mut facts = Vec::new();
    store
        .replay_projection_lineage(Some(TranscriptEventId(1)), |journal| {
            facts.extend(journal.to_vec());
            Ok::<(), SessionError>(())
        })
        .unwrap();
    let mut effects = 0_usize;
    for fact in &facts {
        if let ProjectionFact::Effect {
            id: _id,
            transition: _transition,
        } = fact
        {
            effects = effects.saturating_add(1);
        }
    }
    assert_eq!(effects, 3);
}

#[cfg(unix)]
#[test]
fn session_lock_directory_and_file_are_private() {
    use std::os::unix::fs::PermissionsExt as _;

    let (root, path, workspace) = scratch();
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store.begin_write("main", None, None).unwrap();

    let directory = root.path().join(".sessions.sqlite.locks");
    assert_eq!(
        std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let mut locks = Vec::new();
    for entry in std::fs::read_dir(&directory).unwrap() {
        locks.push(entry.unwrap());
    }
    assert_eq!(locks.len(), 1);
    assert_eq!(
        locks[0].metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn checkpoint_without_its_writer_lease_is_rejected() {
    let (_root, path, workspace) = scratch();
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store
        .begin_write(
            "main",
            Some(SessionInput::Text("interrupted".to_owned())),
            Some(1),
        )
        .unwrap();
    store
        .checkpoint(
            "main",
            &RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(1)]),
        )
        .unwrap();
    let guard = store.write_guard.as_ref().unwrap();
    let lease_ref = guard.lease_ref.clone();
    let lease_object = guard.lease_object.clone();
    let transaction = store.store.transaction().unwrap();
    transaction.delete_ref(&lease_ref, &lease_object).unwrap();
    transaction.commit().unwrap();
    drop(store);

    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let error = match store.recover_abandoned_write(log.active_branch()) {
        Ok(_recovered) => panic!("orphaned checkpoint should be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("without a session writer lease"));
}

#[test]
fn verification_rejects_a_checkpoint_without_its_writer_lease() {
    let (_root, path, workspace) = scratch();
    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store
        .begin_write(
            log.active_branch(),
            Some(SessionInput::Text("interrupted".to_owned())),
            Some(1),
        )
        .unwrap();
    store
        .checkpoint(
            log.active_branch(),
            &RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(1)]),
        )
        .unwrap();
    let guard = store.write_guard.as_ref().unwrap();
    let lease_ref = guard.lease_ref.clone();
    let lease_object = guard.lease_object.clone();
    let transaction = store.store.transaction().unwrap();
    transaction.delete_ref(&lease_ref, &lease_object).unwrap();
    transaction.commit().unwrap();
    drop(store);

    let error = verify_store(&path).unwrap_err();
    assert!(error.to_string().contains("without a session writer lease"));
}

#[test]
fn verification_accepts_one_valid_active_writer_lease() {
    let (_root, path, workspace) = scratch();
    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store
        .begin_write(
            log.active_branch(),
            Some(SessionInput::Text("pending".to_owned())),
            Some(1),
        )
        .unwrap();
    store
        .checkpoint(
            log.active_branch(),
            &RuntimeCheckpoint::new(
                0,
                vec![
                    user_message("pending"),
                    SessionEvent::StateChanged(AgentState::Running),
                    SessionEvent::StepStarted(1),
                ],
            ),
        )
        .unwrap();

    let report = verify_store(&path).unwrap();
    assert_eq!(report.workspaces, 1);
}

#[test]
fn verification_rejects_a_causally_invalid_runtime_checkpoint() {
    let (_root, path, workspace) = scratch();
    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store
        .begin_write(
            log.active_branch(),
            Some(SessionInput::Text("pending".to_owned())),
            Some(1),
        )
        .unwrap();
    store
        .checkpoint(
            log.active_branch(),
            &RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(1)]),
        )
        .unwrap();

    let error = verify_store(&path).unwrap_err();
    assert!(error.to_string().contains("invalid runtime checkpoint"));
}

#[test]
fn verification_rejects_event_manifest_links_that_disagree_with_the_payload() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("one".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(1)],
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    let original = store.heads.get("main").unwrap().clone();
    let manifest = get_event_manifest(&store.store, &original).unwrap();
    let transaction = store.store.transaction().unwrap();
    let replacement = put_typed(&transaction, EVENT, &manifest, Vec::new()).unwrap();
    transaction
        .replace_index(&store.namespace.event_index, &[(0, replacement.clone())])
        .unwrap();
    transaction
        .move_ref(
            &store.namespace.branch_ref("main"),
            Some(&original),
            &replacement,
        )
        .unwrap();
    transaction.commit().unwrap();
    drop(store);

    let error = verify_store(&path).unwrap_err();
    assert!(error.to_string().contains("links disagree"));
}

#[test]
fn verification_accepts_several_model_steps_in_one_turn() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("one".to_owned()),
        Vec::new(),
        vec![
            user_message("one"),
            SessionEvent::StateChanged(AgentState::Running),
            SessionEvent::StepStarted(1),
            SessionEvent::StepStarted(2),
        ],
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    drop(store);

    verify_store(&path).expect("a tool loop of several steps is one turn");
}

#[test]
fn verification_rejects_a_step_that_skips_ahead() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("one".to_owned()),
        Vec::new(),
        vec![
            user_message("one"),
            SessionEvent::StateChanged(AgentState::Running),
            SessionEvent::StepStarted(1),
            SessionEvent::StepStarted(3),
        ],
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    drop(store);

    let error = verify_store(&path).unwrap_err();
    assert!(
        error.to_string().contains("does not follow step"),
        "{error}"
    );
}

#[test]
fn verification_rejects_steps_in_unnumbered_entries() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Diff,
        Vec::new(),
        vec![SessionEvent::StepStarted(1)],
        None,
    );
    persist_transcript(&mut store, &mut log);
    drop(store);

    let error = verify_store(&path).unwrap_err();
    assert!(error.to_string().contains("unnumbered"), "{error}");
}

#[test]
fn verification_rejects_a_gap_in_transcript_turns() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("one".to_owned()),
        Vec::new(),
        vec![
            user_message("one"),
            SessionEvent::StateChanged(AgentState::Running),
            SessionEvent::StepStarted(1),
        ],
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.append(
        SessionInput::Text("three".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(3)],
        Some(3),
    );
    persist_transcript(&mut store, &mut log);
    drop(store);

    let error = verify_store(&path).unwrap_err();
    assert!(error.to_string().contains("does not follow its parent"));
}

#[test]
fn checkpoint_ref_with_the_wrong_owner_is_rejected() {
    let (_root, path, workspace) = scratch();
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    store
        .begin_write(
            "main",
            Some(SessionInput::Text("interrupted".to_owned())),
            Some(1),
        )
        .unwrap();
    store
        .checkpoint(
            "main",
            &RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(1)]),
        )
        .unwrap();
    let guard = store.write_guard.as_ref().unwrap();
    let checkpoint_ref = guard.checkpoint_ref.clone();
    let checkpoint_object = guard.checkpoint_object.clone().unwrap();
    let wrong_ref = format!(
        "{}{}/active",
        store.namespace.session_checkpoint_prefix("main"),
        "0".repeat(64)
    );
    let transaction = store.store.transaction().unwrap();
    transaction
        .delete_ref(&checkpoint_ref, &checkpoint_object)
        .unwrap();
    transaction
        .move_ref(&wrong_ref, None, &checkpoint_object)
        .unwrap();
    transaction.commit().unwrap();
    drop(store);

    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let error = match store.recover_abandoned_write(log.active_branch()) {
        Ok(_recovered) => panic!("mismatched checkpoint owner should be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("owner does not match"));
}

#[test]
fn abandoned_checkpoint_recovers_at_its_reserved_event_id() {
    let (_root, path, workspace) = scratch();
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let input = SessionInput::Text("interrupted".to_owned());
    let reservation = store
        .begin_write("main", Some(input.clone()), Some(1))
        .unwrap();
    let checkpoint = RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(1)]);
    store.checkpoint("main", &checkpoint).unwrap();
    assert_eq!(reservation.event, Some(TranscriptEventId(1)));
    drop(store);

    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let recovered = store
        .recover_abandoned_write(log.active_branch())
        .unwrap()
        .unwrap();
    assert_eq!(recovered.event_id, TranscriptEventId(1));
    assert_eq!(recovered.input, input);
    assert_eq!(recovered.events, checkpoint.events());
    log.append_reserved(
        recovered.event_id,
        recovered.input,
        Vec::new(),
        recovered.events,
        recovered.turn,
    );
    store.persist(&log).unwrap();
    drop(store);

    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert_eq!(log.active_head(), Some(TranscriptEventId(1)));
    assert!(
        store
            .recover_abandoned_write(log.active_branch())
            .unwrap()
            .is_none()
    );
}

#[test]
fn branchless_abandoned_session_can_be_selected_after_another_session_commits() {
    let (_root, path, workspace) = scratch();
    let (mut first, _log) =
        ContentSessionStore::open_fresh_named(&path, &workspace, "first", None).unwrap();
    let reservation = first
        .begin_write(
            "first",
            Some(SessionInput::Text("interrupted".to_owned())),
            Some(1),
        )
        .unwrap();
    first
        .checkpoint(
            "first",
            &RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(1)]),
        )
        .unwrap();
    assert_eq!(reservation.event, Some(TranscriptEventId(1)));
    drop(first);

    let (mut second, mut second_log) =
        ContentSessionStore::open_fresh_named(&path, &workspace, "second", None).unwrap();
    let second_input = SessionInput::Text("second".to_owned());
    let reservation = second
        .begin_write("second", Some(second_input.clone()), Some(1))
        .unwrap();
    second_log.set_persisted_event_count(reservation.event_high_water);
    second_log.append_reserved(
        reservation.event.unwrap(),
        second_input,
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    second.persist(&second_log).unwrap();
    drop(second);

    let (mut first, mut first_log) =
        ContentSessionStore::open_named(&path, &workspace, "first").unwrap();
    let recovered = first.recover_abandoned_write("first").unwrap().unwrap();
    first_log.append_reserved(
        recovered.event_id,
        recovered.input,
        Vec::new(),
        recovered.events,
        recovered.turn,
    );
    first.persist(&first_log).unwrap();

    let content = ContentStore::open(&path).unwrap();
    let namespace = SessionNamespace::new(&workspace);
    assert_eq!(content.refs(&namespace.branch_prefix).unwrap().len(), 2);
    assert_eq!(
        content.index_entries(&namespace.event_index).unwrap().len(),
        2
    );
}

#[test]
fn lease_without_checkpoint_clears_and_leaves_a_sparse_reservation() {
    let (_root, path, workspace) = scratch();
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let reservation = store
        .begin_write("main", Some(SessionInput::Text("lost".to_owned())), Some(1))
        .unwrap();
    assert_eq!(reservation.event, Some(TranscriptEventId(1)));
    drop(store);

    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert!(
        store
            .recover_abandoned_write(log.active_branch())
            .unwrap()
            .is_none()
    );
    let reservation = store
        .begin_write("main", Some(SessionInput::Text("next".to_owned())), Some(1))
        .unwrap();
    assert_eq!(reservation.event, Some(TranscriptEventId(2)));
}

#[test]
fn unfinished_switch_and_fork_do_not_change_durable_selection_or_heads() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("main".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.select_branch("other".to_owned(), Some(TranscriptEventId(1)));
    persist_transcript(&mut store, &mut log);
    log.set_active_branch("main");
    persist_transcript(&mut store, &mut log);

    store.begin_write("other", None, None).unwrap();
    assert_eq!(
        store
            .store
            .setting(&store.namespace.active_branch_setting)
            .unwrap()
            .as_deref(),
        Some("main")
    );
    drop(store);
    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert!(store.recover_abandoned_write("other").unwrap().is_none());
    assert_eq!(log.active_branch(), "main");

    store.begin_write("fork", None, None).unwrap();
    assert!(
        store
            .store
            .ref_target(&store.namespace.branch_ref("fork"))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .store
            .setting(&store.namespace.active_branch_setting)
            .unwrap()
            .as_deref(),
        Some("main")
    );
    drop(store);
    let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert!(store.recover_abandoned_write("fork").unwrap().is_none());
    assert_eq!(log.active_branch(), "main");
    assert!(
        store
            .store
            .ref_target(&store.namespace.branch_ref("fork"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn distinct_sessions_reserve_and_persist_without_a_workspace_writer_lock() {
    let (_root, path, workspace) = scratch();
    let (mut first, mut first_log) =
        ContentSessionStore::open_fresh_named(&path, &workspace, "first", None).unwrap();
    let (mut second, mut second_log) =
        ContentSessionStore::open_fresh_named(&path, &workspace, "second", None).unwrap();
    let first_input = SessionInput::Text("first".to_owned());
    let first_reservation = first
        .begin_write("first", Some(first_input.clone()), Some(1))
        .unwrap();
    first_log.set_persisted_event_count(first_reservation.event_high_water);
    first_log.append_reserved(
        first_reservation.event.unwrap(),
        first_input,
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    let second_input = SessionInput::Text("second".to_owned());
    let second_reservation = second
        .begin_write("second", Some(second_input.clone()), Some(1))
        .unwrap();
    second_log.set_persisted_event_count(second_reservation.event_high_water);
    second_log.append_reserved(
        second_reservation.event.unwrap(),
        second_input,
        Vec::new(),
        Vec::new(),
        Some(1),
    );

    second.persist(&second_log).unwrap();
    first.persist(&first_log).unwrap();

    assert_eq!(first_reservation.event, Some(TranscriptEventId(1)));
    assert_eq!(second_reservation.event, Some(TranscriptEventId(2)));
    let content = ContentStore::open(&path).unwrap();
    let namespace = SessionNamespace::new(&workspace);
    assert_eq!(
        content.index_entries(&namespace.event_index).unwrap().len(),
        2
    );
}

#[test]
fn branch_created_by_another_connection_is_listed_but_conflicts_until_reopened() {
    let (_root, path, workspace) = scratch();
    let (mut first, first_log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let (mut second, mut second_log) =
        ContentSessionStore::open_fresh_named(&path, &workspace, "second", Some("named")).unwrap();
    second_log.append(
        SessionInput::Text("second".to_owned()),
        Vec::new(),
        vec![
            user_message("second"),
            SessionEvent::StateChanged(AgentState::Running),
            SessionEvent::StepStarted(1),
        ],
        Some(1),
    );
    persist_transcript(&mut second, &mut second_log);
    second_log.commit_pending();
    drop(second);

    let summaries = first.summaries(&first_log).unwrap();
    let mut ids = Vec::new();
    for summary in &summaries {
        ids.push(summary.id.clone());
    }
    assert_eq!(ids, vec!["second".to_owned(), "main".to_owned()]);
    let error = match first.begin_write(
        "second",
        Some(SessionInput::Text("more".to_owned())),
        Some(2),
    ) {
        Ok(_reservation) => panic!("a branch this process never loaded must not be writable"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("moved concurrently"));
    drop(first);

    let (mut reopened, mut log) =
        ContentSessionStore::open_named(&path, &workspace, "second").unwrap();
    assert_eq!(reopened.display_name("second"), Some("named"));
    let reservation = reopened
        .begin_write(
            "second",
            Some(SessionInput::Text("more".to_owned())),
            Some(2),
        )
        .unwrap();
    log.set_persisted_event_count(reservation.event_high_water);
    log.append_reserved(
        reservation.event.unwrap(),
        SessionInput::Text("more".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(2)],
        Some(2),
    );
    reopened.persist(&log).unwrap();

    let (_store, log) = ContentSessionStore::open_named(&path, &workspace, "second").unwrap();
    assert_eq!(log.active_head(), Some(TranscriptEventId(2)));
    verify_store(&path).unwrap();
}

#[test]
fn persist_carries_forward_a_rename_made_by_another_connection() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("main".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    rename_session(&path, &workspace, "main", "renamed").unwrap();
    assert_eq!(store.display_name("main"), None);

    log.append(
        SessionInput::Text("again".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(2),
    );
    persist_transcript(&mut store, &mut log);

    assert_eq!(store.display_name("main"), Some("renamed"));
    let summaries = list_sessions(&path, &workspace).unwrap();
    assert_eq!(summaries[0].name.as_deref(), Some("renamed"));
    assert_eq!(summaries[0].last_event, Some(2));
}

#[test]
fn summaries_include_sessions_created_and_renamed_by_another_connection() {
    let (_root, path, workspace) = scratch();
    let (mut first, mut first_log) = ContentSessionStore::open(&path, &workspace).unwrap();
    first_log.append(
        SessionInput::Text("main".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    persist_transcript(&mut first, &mut first_log);
    first_log.commit_pending();
    let (mut second, mut second_log) =
        ContentSessionStore::open_fresh_named(&path, &workspace, "second", None).unwrap();
    second_log.append(
        SessionInput::Text("second".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    persist_transcript(&mut second, &mut second_log);
    drop(second);
    rename_session(&path, &workspace, "main", "renamed").unwrap();

    let summaries = first.summaries(&first_log).unwrap();

    assert_eq!(summaries.len(), 2);
    let mut names = Vec::new();
    for summary in &summaries {
        names.push((summary.id.clone(), summary.name.clone()));
    }
    names.sort();
    assert_eq!(
        names,
        vec![
            ("main".to_owned(), Some("renamed".to_owned())),
            ("second".to_owned(), None)
        ]
    );
}

#[test]
fn recovered_old_reservation_preserves_later_session_heads() {
    let (_root, path, workspace) = scratch();
    let (mut first, mut first_log) =
        ContentSessionStore::open_fresh_named(&path, &workspace, "first", None).unwrap();
    let first_seed = SessionInput::Text("seed".to_owned());
    let seed_reservation = first
        .begin_write("first", Some(first_seed.clone()), Some(1))
        .unwrap();
    first_log.set_persisted_event_count(seed_reservation.event_high_water);
    first_log.append_reserved(
        seed_reservation.event.unwrap(),
        first_seed,
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    first.persist(&first_log).unwrap();
    first_log.commit_pending();
    let first_input = SessionInput::Text("first".to_owned());
    let first_reservation = first
        .begin_write("first", Some(first_input.clone()), Some(2))
        .unwrap();
    first
        .checkpoint(
            "first",
            &RuntimeCheckpoint::new(0, vec![SessionEvent::StepStarted(2)]),
        )
        .unwrap();
    assert_eq!(first_reservation.event, Some(TranscriptEventId(2)));
    drop(first);

    for (name, expected) in [("second", 3), ("third", 4)] {
        let (mut store, mut log) =
            ContentSessionStore::open_fresh_named(&path, &workspace, name, None).unwrap();
        let input = SessionInput::Text(name.to_owned());
        let reservation = store
            .begin_write(name, Some(input.clone()), Some(1))
            .unwrap();
        assert_eq!(reservation.event, Some(TranscriptEventId(expected)));
        log.set_persisted_event_count(reservation.event_high_water);
        log.append_reserved(
            reservation.event.unwrap(),
            input,
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        store.persist(&log).unwrap();
    }

    let (mut first, mut first_log) =
        ContentSessionStore::open_named(&path, &workspace, "first").unwrap();
    let recovered = first.recover_abandoned_write("first").unwrap().unwrap();
    first_log.append_reserved(
        recovered.event_id,
        recovered.input,
        Vec::new(),
        recovered.events,
        recovered.turn,
    );
    first.persist(&first_log).unwrap();

    let content = ContentStore::open(&path).unwrap();
    let namespace = SessionNamespace::new(&workspace);
    let heads = content.refs(&namespace.branch_prefix).unwrap();
    assert_eq!(heads.len(), 3);
    assert_eq!(
        content.index_entries(&namespace.event_index).unwrap().len(),
        4
    );
}

#[test]
fn identical_sibling_events_have_distinct_occurrence_ids() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("base".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(1)],
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.append(SessionInput::Diff, Vec::new(), Vec::new(), None);
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.select_branch("fork".to_owned(), Some(TranscriptEventId(1)));
    let sibling = log.append(SessionInput::Diff, Vec::new(), Vec::new(), None);

    persist_transcript(&mut store, &mut log);

    assert_eq!(sibling, TranscriptEventId(3));
    let main = store.heads.get("main").unwrap();
    let fork = store.heads.get("fork").unwrap();
    assert_ne!(main, fork);
}

fn main_and_fork(path: &std::path::Path, workspace: &std::path::Path) -> ContentSessionStore {
    let (mut store, mut log) = ContentSessionStore::open(path, workspace).unwrap();
    log.append(
        SessionInput::Text("base".to_owned()),
        Vec::new(),
        vec![
            user_message("base"),
            SessionEvent::StateChanged(AgentState::Running),
            SessionEvent::StepStarted(1),
        ],
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.append(
        SessionInput::Text("main only".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(2)],
        Some(2),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.select_branch("fork".to_owned(), Some(TranscriptEventId(1)));
    log.append(
        SessionInput::Text("fork only".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(2)],
        Some(2),
    );
    persist_transcript(&mut store, &mut log);
    store
}

#[test]
fn deletion_preserves_reachable_event_ids_and_the_global_high_water() {
    let (_root, path, workspace) = scratch();
    let store = main_and_fork(&path, &workspace);
    drop(store);

    delete_session(&path, &workspace, "main").unwrap();
    let (mut store, mut fork) = ContentSessionStore::open_named(&path, &workspace, "fork").unwrap();

    assert_eq!(fork.active_head(), Some(TranscriptEventId(3)));
    assert_eq!(
        fork.lineage(fork.active_head()),
        vec![TranscriptEventId(1), TranscriptEventId(3)]
    );
    let next = fork.append(
        SessionInput::Text("after deletion".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(3)],
        Some(3),
    );
    assert_eq!(next, TranscriptEventId(4));
    persist_transcript(&mut store, &mut fork);
    drop(store);

    let report = rebuild_store(&path).unwrap();
    assert_eq!(report.index_entries, 3);
    let (mut store, mut fork) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert_eq!(store.event_high_water(), 4);
    assert_eq!(
        fork.lineage(fork.active_head()),
        vec![
            TranscriptEventId(1),
            TranscriptEventId(3),
            TranscriptEventId(4)
        ]
    );
    let next = fork.append(
        SessionInput::Text("after rebuild".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(4)],
        Some(4),
    );
    assert_eq!(next, TranscriptEventId(5));
    persist_transcript(&mut store, &mut fork);
}

#[test]
fn prune_drops_deleted_session_objects_but_keeps_reachable_lineage() {
    let (_root, path, workspace) = scratch();
    let store = main_and_fork(&path, &workspace);
    let main_head = store.heads.get("main").unwrap().clone();
    let shared = indexed_event_object(
        &store.store,
        &store.namespace.event_index,
        TranscriptEventId(1),
    )
    .unwrap();
    drop(store);
    delete_session(&path, &workspace, "main").unwrap();

    let report = prune_store(&path).unwrap();

    assert_eq!(report.workspaces, 1);
    assert_eq!(report.index_entries, 1);
    assert!(report.objects > 0);
    assert!(report.derivations > 0);
    verify_store(&path).unwrap();
    let content = ContentStore::open_read_only(&path).unwrap();
    assert!(content.get_object(&main_head).unwrap().is_none());
    assert!(content.get_object(&shared).unwrap().is_some());
    drop(content);
    let (mut store, mut fork) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert_eq!(fork.active_branch(), "fork");
    assert_eq!(
        fork.lineage(fork.active_head()),
        vec![TranscriptEventId(1), TranscriptEventId(3)]
    );
    assert_eq!(store.event_high_water(), 3);
    let next = fork.append(
        SessionInput::Text("after prune".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(3)],
        Some(3),
    );
    assert_eq!(next, TranscriptEventId(4));
    persist_transcript(&mut store, &mut fork);
    verify_store(&path).unwrap();
}

#[test]
fn prune_keeps_the_objects_of_an_in_flight_write() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let (attempt, output, response) = model_round();
    let input = SessionInput::Text("hello".to_owned());
    let reservation = store
        .begin_write("main", Some(input.clone()), Some(1))
        .unwrap();
    log.set_persisted_event_count(reservation.event_high_water);
    let events = vec![
        user_message("hello"),
        SessionEvent::StateChanged(AgentState::Running),
        SessionEvent::StepStarted(1),
        SessionEvent::ModelAttemptPrepared(attempt),
        SessionEvent::ModelOutputReceived(output),
        SessionEvent::ModelResponded(response),
        SessionEvent::StateChanged(AgentState::AwaitingUser),
    ];
    store
        .checkpoint("main", &RuntimeCheckpoint::new(0, events.clone()))
        .unwrap();

    let report = prune_store(&path).unwrap();

    assert_eq!(report.objects, 0);
    assert_eq!(report.index_entries, 0);
    log.append_reserved(
        reservation.event.unwrap(),
        input,
        Vec::new(),
        events.clone(),
        Some(1),
    );
    store.persist(&log).unwrap();
    drop(store);
    verify_store(&path).unwrap();
    let (store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert_eq!(
        store.load_entry_events(TranscriptEventId(1)).unwrap(),
        events
    );
}

#[test]
fn deleting_the_active_session_selects_a_remaining_session() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("main".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(1)],
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.select_branch("other".to_owned(), Some(TranscriptEventId(1)));
    persist_transcript(&mut store, &mut log);
    drop(store);

    delete_session(&path, &workspace, "main").unwrap();
    let (_store, log) = ContentSessionStore::open(&path, &workspace).unwrap();

    assert_eq!(log.active_branch(), "other");
    assert_eq!(log.active_head(), Some(TranscriptEventId(1)));
}

#[test]
fn deleting_a_session_with_an_active_writer_is_rejected() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("main".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    store
        .begin_write(
            "main",
            Some(SessionInput::Text("pending".to_owned())),
            Some(2),
        )
        .unwrap();

    let error = delete_session(&path, &workspace, "main").unwrap_err();
    assert!(error.to_string().contains("active writer"));
}

#[test]
fn deleting_an_inactive_then_the_last_session_preserves_catalog_state() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("main".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(1)],
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.select_branch("other".to_owned(), Some(TranscriptEventId(1)));
    persist_transcript(&mut store, &mut log);
    log.set_active_branch("main");
    persist_transcript(&mut store, &mut log);
    drop(store);

    delete_session(&path, &workspace, "other").unwrap();
    let (store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert_eq!(log.active_branch(), "main");
    assert_eq!(log.active_head(), Some(TranscriptEventId(1)));
    assert_eq!(store.heads.len(), 1);
    drop(store);

    delete_session(&path, &workspace, "main").unwrap();
    let content = ContentStore::open(&path).unwrap();
    let namespace = SessionNamespace::new(&workspace);
    assert_eq!(
        content.setting(&namespace.active_branch_setting).unwrap(),
        None
    );
    assert_eq!(
        content.index_entries(&namespace.event_index).unwrap().len(),
        1
    );
    drop(content);
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert_eq!(log.active_branch(), "main");
    assert_eq!(log.active_head(), None);
    assert_eq!(log.persisted_event_count(), 1);
    let next = log.append(
        SessionInput::Text("new main".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    assert_eq!(next, TranscriptEventId(2));
    persist_transcript(&mut store, &mut log);
}

fn assert_corrupt_event_id_is_rejected(id: TranscriptEventId, rebuild_error: &str) {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("event".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    let original = store.heads.get("main").unwrap().clone();
    let object = store.store.get_object(&original).unwrap().unwrap();
    let mut manifest = get_event_manifest(&store.store, &original).unwrap();
    manifest.id = id;
    let transaction = store.store.transaction().unwrap();
    let corrupt = put_typed(&transaction, EVENT, &manifest, object.links().to_vec()).unwrap();
    transaction
        .move_ref(
            &store.namespace.branch_ref("main"),
            Some(&original),
            &corrupt,
        )
        .unwrap();
    transaction.commit().unwrap();
    drop(store);

    assert!(verify_store(&path).is_err());
    let error = rebuild_store(&path).unwrap_err();
    assert!(error.to_string().contains(rebuild_error));
}

#[test]
fn corrupt_explicit_event_ids_fail_verification_and_rebuild() {
    assert_corrupt_event_id_is_rejected(TranscriptEventId(0), "identifier is invalid");
    assert_corrupt_event_id_is_rejected(TranscriptEventId(2), "exceeds");
}

#[test]
fn rebuild_rejects_two_objects_claiming_one_event_id() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("first".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.append(
        SessionInput::Text("second".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(2),
    );
    persist_transcript(&mut store, &mut log);
    let head = store.heads.get("main").unwrap().clone();
    let object = store.store.get_object(&head).unwrap().unwrap();
    let mut manifest = get_event_manifest(&store.store, &head).unwrap();
    manifest.turn = Some(99);
    let transaction = store.store.transaction().unwrap();
    let corrupt = put_typed(&transaction, EVENT, &manifest, object.links().to_vec()).unwrap();
    transaction
        .move_ref(&store.namespace.branch_ref("fork"), None, &corrupt)
        .unwrap();
    transaction.commit().unwrap();
    drop(store);

    let error = rebuild_store(&path).unwrap_err();
    assert!(error.to_string().contains("same identifier 2"));
}

#[test]
fn rebuild_skips_a_branch_headed_by_the_workspace_root() {
    let (_root, path, workspace) = scratch();
    let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let branch = store.namespace.branch_ref("main");
    let transaction = store.store.transaction().unwrap();
    transaction.move_ref(&branch, None, &store.root).unwrap();
    transaction.commit().unwrap();
    drop(store);

    let report = rebuild_store(&path).unwrap();

    assert_eq!(report.workspaces, 1);
    assert_eq!(report.index_entries, 0);
}

#[test]
fn failed_persist_leaves_store_state_unchanged_and_can_be_retried() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("hello".to_owned()),
        Vec::new(),
        Vec::new(),
        Some(1),
    );
    let reservation = store
        .begin_write(
            "main",
            Some(SessionInput::Text("hello".to_owned())),
            Some(1),
        )
        .unwrap();
    log.set_persisted_event_count(reservation.event_high_water);
    let checkpoint = store.write_guard.as_ref().unwrap().checkpoint_ref.clone();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "INSERT INTO refs (name, object_id) VALUES (?1, ?2)",
            rusqlite::params![checkpoint, store.root.as_str()],
        )
        .unwrap();

    let error = store.persist(&log).unwrap_err();

    assert!(error.to_string().contains("runtime checkpoint changed"));
    assert_eq!(store.event_high_water(), 1);
    assert!(store.heads.is_empty());
    assert!(store.metadata.entries.is_empty());
    assert!(store.metadata.heads.is_empty());
    assert!(store.write_guard.is_some());

    connection
        .execute("DELETE FROM refs WHERE name = ?1", [checkpoint])
        .unwrap();
    store.persist(&log).unwrap();
    log.commit_pending();
    assert_eq!(store.event_high_water(), 1);
    assert_eq!(store.heads.len(), 1);
    assert_eq!(store.metadata.entries.len(), 1);
    assert_eq!(store.metadata.heads.len(), 1);
    drop(connection);
    drop(store);

    let (_store, mut restored) = ContentSessionStore::open(&path, &workspace).unwrap();
    restored.clear_catalog_agent_events();
    assert_eq!(restored, log);
}

#[test]
fn persisted_entry_events_remain_exact_and_reject_unpersisted_ids() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let expected = vec![
        SessionEvent::StepStarted(1),
        SessionEvent::StateChanged(AgentState::AwaitingUser),
    ];
    log.append(
        SessionInput::Text("one".to_owned()),
        Vec::new(),
        expected.clone(),
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.append(
        SessionInput::Text("pending".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(2)],
        Some(2),
    );

    assert!(
        store
            .load_entry_events(TranscriptEventId(0))
            .unwrap_err()
            .to_string()
            .contains("identifier is invalid")
    );
    assert!(
        store
            .load_entry_events(TranscriptEventId(2))
            .unwrap_err()
            .to_string()
            .contains("is not persisted")
    );
    drop(store);

    let (store, restored) = ContentSessionStore::open(&path, &workspace).unwrap();
    let entry = restored.event(TranscriptEventId(1)).unwrap();
    assert!(entry.agent_events.is_empty());
    assert_eq!(
        store.load_entry_events(TranscriptEventId(1)).unwrap(),
        expected
    );
}

#[test]
fn inspection_loads_metadata_before_one_targeted_journal() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let first = vec![SessionEvent::StepStarted(1)];
    let second = vec![SessionEvent::StateChanged(AgentState::Running)];
    log.append(
        SessionInput::Text("one".to_owned()),
        Vec::new(),
        first.clone(),
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.append(
        SessionInput::Text("two".to_owned()),
        Vec::new(),
        second,
        Some(2),
    );
    persist_transcript(&mut store, &mut log);
    drop(store);

    reset_object_read_metrics();
    let snapshot = inspect_session(&path, &workspace, "main").unwrap();
    assert_eq!(object_reads_for_kind(JOURNAL_EVENT.kind), 0);
    for entry in snapshot.log.active_events() {
        assert!(entry.agent_events.is_empty());
    }
    assert_eq!(snapshot.entry_events(TranscriptEventId(1)).unwrap(), first);
    assert_eq!(object_reads_for_kind(JOURNAL_EVENT.kind), 1);
    for entry in snapshot.log.active_events() {
        assert!(entry.agent_events.is_empty());
    }
}

#[test]
fn lightweight_replay_skips_heavy_model_objects_but_targeted_loading_is_exact() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let (attempt, output, response) = model_round();
    let events = vec![
        user_message("hello"),
        SessionEvent::StateChanged(AgentState::Running),
        SessionEvent::StepStarted(1),
        SessionEvent::ModelAttemptPrepared(attempt.clone()),
        SessionEvent::ModelOutputReceived(output),
        SessionEvent::ModelResponded(response),
        SessionEvent::StateChanged(AgentState::AwaitingUser),
    ];
    log.append(
        SessionInput::Text("hello".to_owned()),
        Vec::new(),
        events.clone(),
        Some(1),
    );
    persist_transcript(&mut store, &mut log);

    reset_object_read_metrics();
    store
        .replay_projection_lineage(Some(TranscriptEventId(1)), |_facts| {
            Ok::<(), SessionError>(())
        })
        .unwrap();
    for kind in [
        "ansi.model_request",
        "ansi.system_prompt",
        "ansi.conversation_prefix",
        "ansi.model_tool_definition",
        "ansi.provider_response",
    ] {
        assert_eq!(object_reads_for_kind(kind), 0);
    }

    let restored = store.load_entry_events(TranscriptEventId(1)).unwrap();
    assert_eq!(restored, events);
    assert!(object_reads_for_kind("ansi.model_request") > 0);
    assert!(object_reads_for_kind("ansi.system_prompt") > 0);
    assert!(object_reads_for_kind("ansi.conversation_prefix") > 0);
    assert!(object_reads_for_kind("ansi.provider_response") > 0);
    let SessionEvent::ModelAttemptPrepared(restored_attempt) = &restored[3] else {
        panic!("targeted loading should reconstruct the model attempt");
    };
    assert_eq!(restored_attempt.request, attempt.request);
}

#[test]
fn persisted_lineage_events_follow_the_selected_branch() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    let first = vec![SessionEvent::StepStarted(1)];
    let main = vec![SessionEvent::StepStarted(2)];
    let fork = vec![SessionEvent::StateChanged(AgentState::AwaitingUser)];
    log.append(
        SessionInput::Text("one".to_owned()),
        Vec::new(),
        first.clone(),
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.append(
        SessionInput::Text("main".to_owned()),
        Vec::new(),
        main,
        Some(2),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.select_branch("fork".to_owned(), Some(TranscriptEventId(1)));
    log.append(
        SessionInput::Text("fork".to_owned()),
        Vec::new(),
        fork.clone(),
        Some(2),
    );
    persist_transcript(&mut store, &mut log);

    reset_replay_journal_metrics();
    let mut restored = Vec::new();
    store
        .replay_lineage(Some(TranscriptEventId(3)), |events| {
            restored.push(events.to_vec());
            Ok::<(), SessionError>(())
        })
        .unwrap();
    assert_eq!(restored, vec![first, fork]);
    assert_eq!(replay_journal_metrics(), (0, 1, 2));

    reset_replay_journal_metrics();
    let mut facts = Vec::new();
    store
        .replay_projection_lineage(Some(TranscriptEventId(3)), |journal| {
            facts.push(journal.to_vec());
            Ok::<(), SessionError>(())
        })
        .unwrap();
    let [first, second] = facts.as_slice() else {
        panic!("projection replay should hydrate two journal batches");
    };
    let [ProjectionFact::StepStarted(1)] = first.as_slice() else {
        panic!("the first journal should contain the turn start");
    };
    let [ProjectionFact::StateChanged(AgentState::AwaitingUser)] = second.as_slice() else {
        panic!("the second journal should contain the state transition");
    };
    assert_eq!(replay_journal_metrics(), (0, 1, 2));

    reset_replay_journal_metrics();
    let mut callbacks = 0_usize;
    let error = store
        .replay_lineage(Some(TranscriptEventId(3)), |_events| {
            callbacks = callbacks.saturating_add(1);
            Err(SessionError::invalid("stop replay"))
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "stop replay");
    assert_eq!(callbacks, 1);
    assert_eq!(replay_journal_metrics(), (0, 1, 1));

    let mut empty_callbacks = 0_usize;
    store
        .replay_lineage(None, |_events| {
            empty_callbacks = empty_callbacks.saturating_add(1);
            Ok::<(), SessionError>(())
        })
        .unwrap();
    assert_eq!(empty_callbacks, 0);
}

#[test]
fn ordinary_open_loads_only_the_selected_lineage_and_appends_at_the_global_high_water() {
    let (_root, path, workspace) = scratch();
    let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
    log.append(
        SessionInput::Text("first".to_owned()),
        Vec::new(),
        vec![
            user_message("first"),
            SessionEvent::StateChanged(AgentState::Running),
            SessionEvent::StepStarted(1),
        ],
        Some(1),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.append(
        SessionInput::Text("main".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(2)],
        Some(2),
    );
    persist_transcript(&mut store, &mut log);
    log.commit_pending();
    log.select_branch("fork".to_owned(), Some(TranscriptEventId(1)));
    log.append(
        SessionInput::Text("fork".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(2)],
        Some(2),
    );
    persist_transcript(&mut store, &mut log);
    drop(store);

    let (mut store, mut fork) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert_eq!(store.event_high_water(), 3);
    assert_eq!(fork.persisted_event_count(), 3);
    assert_eq!(fork.catalog().len(), 2);
    assert!(fork.catalog().contains_key(&TranscriptEventId(1)));
    assert!(fork.catalog().contains_key(&TranscriptEventId(3)));
    assert!(!fork.catalog().contains_key(&TranscriptEventId(2)));
    for event in fork.catalog().values() {
        assert!(event.agent_events.is_empty());
    }

    let main = store.load_branch_log("main".to_owned()).unwrap();
    assert_eq!(main.catalog().len(), 2);
    assert!(main.catalog().contains_key(&TranscriptEventId(1)));
    assert!(main.catalog().contains_key(&TranscriptEventId(2)));
    assert!(!main.catalog().contains_key(&TranscriptEventId(3)));

    let id = fork.append(
        SessionInput::Text("fork again".to_owned()),
        Vec::new(),
        vec![SessionEvent::StepStarted(3)],
        Some(3),
    );
    assert_eq!(id, TranscriptEventId(4));
    persist_transcript(&mut store, &mut fork);
    drop(store);

    let (_store, resumed) = ContentSessionStore::open(&path, &workspace).unwrap();
    assert_eq!(resumed.catalog().len(), 3);
    assert!(resumed.catalog().contains_key(&TranscriptEventId(1)));
    assert!(resumed.catalog().contains_key(&TranscriptEventId(3)));
    assert!(resumed.catalog().contains_key(&TranscriptEventId(4)));
    assert!(!resumed.catalog().contains_key(&TranscriptEventId(2)));

    let report = verify_store(&path).unwrap();
    assert_eq!(report.sessions, 2);
    assert_eq!(report.index_entries, 4);
}

#[test]
fn explicit_context_transform_uses_one_id_manifest_and_one_deduplicated_derivation() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("context.sqlite");
    let mut source = Conversation::new("original task").unwrap();
    source
        .push_assistant(AssistantMessage::text("original answer"))
        .unwrap();
    source.push_user(UserMessage::new("follow up")).unwrap();
    let replacement = Conversation::new("compacted summary").unwrap();
    let transform = ContextTransform::new("test-summary", "v1", source, replacement);
    let mut store = ContentStore::open(&path).unwrap();
    let transaction = store.transaction().unwrap();
    let id = put_context_transform(&transaction, &transform).unwrap();
    let repeated = put_context_transform(&transaction, &transform).unwrap();
    assert_eq!(repeated, id);
    transaction.commit().unwrap();

    let object = store.get_object(&id).unwrap().unwrap();
    assert_eq!(object.kind(), "ansi.context_transform");
    assert_eq!(object.schema(), "ansi.context_transform.v2");
    assert_eq!(object.links().len(), 2);
    let manifest = object.decode_cbor::<serde_json::Value>().unwrap();
    let fields = manifest.as_object().unwrap();
    assert_eq!(fields.len(), 6);
    assert_eq!(
        manifest.get("id").and_then(serde_json::Value::as_str),
        Some(transform.id().as_str())
    );
    assert_eq!(
        manifest.get("producer").and_then(serde_json::Value::as_str),
        Some("test-summary")
    );
    assert_eq!(
        manifest.get("version").and_then(serde_json::Value::as_str),
        Some("v1")
    );
    assert_eq!(manifest.get("parameters"), Some(&serde_json::json!({})));
    assert_eq!(
        manifest.get("source").and_then(serde_json::Value::as_str),
        Some(object.links()[0].as_str())
    );
    assert_eq!(
        manifest
            .get("replacement")
            .and_then(serde_json::Value::as_str),
        Some(object.links()[1].as_str())
    );
    let source = store.get_object(&object.links()[0]).unwrap().unwrap();
    let replacement = store.get_object(&object.links()[1]).unwrap().unwrap();
    assert_eq!(source.kind(), "ansi.conversation_prefix");
    assert_eq!(source.schema(), "ansi.conversation_prefix.v2");
    assert_eq!(source.links().len(), 3);
    assert_eq!(replacement.kind(), "ansi.conversation_prefix");
    assert_eq!(replacement.schema(), "ansi.conversation_prefix.v2");
    assert_eq!(replacement.links().len(), 1);
    let report = store.verify().unwrap();
    assert_eq!(report.derivations, 1);
    drop(store);

    let connection = rusqlite::Connection::open(path).unwrap();
    let derivation = connection
        .query_row(
            "SELECT derivation_json FROM derivations WHERE producer = 'test-summary:v1'",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .unwrap();
    let derivation: serde_json::Value = serde_json::from_slice(&derivation).unwrap();
    assert_eq!(
        derivation.get("inputs"),
        Some(&serde_json::json!([object.links()[0].as_str()]))
    );
    assert_eq!(
        derivation.get("output").and_then(serde_json::Value::as_str),
        Some(object.links()[1].as_str())
    );
    assert_eq!(derivation.get("params"), Some(&serde_json::json!({})));
}

#[test]
fn event_manifest_vector_round_trips_through_the_schema_types() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../spec/vectors/cas-v1.json")).unwrap();
    let mut checked = 0_usize;
    for vector in vectors["objects"].as_array().unwrap() {
        if vector["kind"] != EVENT.kind {
            continue;
        }
        let manifest: super::schema::EventManifest =
            serde_json::from_value(vector["value"].clone()).unwrap();
        let mut links = Vec::new();
        for link in vector["links"].as_array().unwrap() {
            links.push(link.as_str().unwrap().parse().unwrap());
        }
        assert_eq!(manifest.links(), links);
        let object = crate::store::content::StoredObject::new_cbor(
            EVENT.kind,
            EVENT.schema,
            &manifest,
            links,
        )
        .unwrap();
        assert_eq!(
            object.id().unwrap().as_str(),
            vector["id"].as_str().unwrap()
        );
        checked = checked.saturating_add(1);
    }
    assert_eq!(checked, 1);
}
