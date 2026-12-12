//! One line per session the runtime has a record of: what a picker, a
//! resume, or a lookup by name needs. It is computed in one pass beside
//! the journal, where every read is indexed, and served as the root file
//! `sessions/index`, so a client reads it as one file rather than walking
//! every session's directory one request at a time.

use std::path::PathBuf;

use ansi_dispatch::DispatchError;

use crate::Projection;
use crate::journal_read::JournalRead;

pub use ansi_protocol::{Selection, SessionIndexEntry, select_session};
/// Every session with a first turn, then every shell binding without one.
/// `workspace_of` resolves a revision id to its project root.
///
/// # Errors
///
/// Returns [`DispatchError`] when the journal cannot be read.
pub fn session_index(
    journal: &dyn JournalRead,
    mut workspace_of: impl FnMut(&str) -> Option<PathBuf>,
) -> Result<Vec<SessionIndexEntry>, DispatchError> {
    let projection = Projection::new(journal);
    let mut names = projection.session_names()?;
    let mut bindings = projection.shell_bindings()?;
    let mut entries = match journal.session_previews()? {
        Some(entries) => entries,
        None => previews_from_journal(&projection)?,
    };
    for entry in &mut entries {
        bindings.remove(&entry.id);
        entry.name = names.remove(&entry.id);
        entry.workspace = entry.revision_id.as_deref().and_then(&mut workspace_of);
    }
    for (id, workspace) in bindings {
        entries.push(SessionIndexEntry {
            name: names.remove(&id),
            latest_cursor: projection.latest_cursor(&id)?,
            id,
            agent: String::new(),
            revision_id: None,
            preview: None,
            turns: 0,
            workspace: Some(workspace),
        });
    }
    Ok(entries)
}

// Readers without a batch operation retain the journal-only path.
fn previews_from_journal(
    projection: &Projection<'_>,
) -> Result<Vec<SessionIndexEntry>, DispatchError> {
    let mut entries = Vec::new();
    for (id, first) in projection.first_turns()? {
        entries.push(SessionIndexEntry {
            name: None,
            workspace: None,
            agent: first.target_agent().to_owned(),
            revision_id: first.project_revision().map(str::to_owned),
            preview: Some(projection.turn_input(&first)?),
            turns: projection.turns(&id)?.len(),
            latest_cursor: projection.latest_cursor(&id)?,
            id,
        });
    }
    Ok(entries)
}

#[test]
fn batched_previews_preserve_first_input_activity_and_shell_only_bindings() {
    use ansi_dispatch::{
        Dispatch, RuntimeEventIdentity, SessionMessageIdentities, SessionMessageRequest,
    };
    use ansi_journal::{DraftEvent, Event};
    use serde_json::json;
    let mut db = Dispatch::open_in_memory().unwrap();
    for (n, id) in ["z", "b", "z"].into_iter().enumerate() {
        let identity = |field: &str| RuntimeEventIdentity::new(format!("{field}-{n}"), 42).unwrap();
        let request = SessionMessageRequest::new(
            format!("input {n}"),
            "agent",
            id.parse().unwrap(),
            format!("rev-{n}"),
            format!("run-{n}").parse().unwrap(),
        );
        db.submit_session_message(
            &request,
            SessionMessageIdentities::new(identity("wait"), identity("input"), identity("queue")),
        )
        .unwrap();
    }
    let before = Projection::new(&db).latest_cursor("z").unwrap();
    for (key, id, kind, payload) in [
        (
            "rename",
            "z",
            crate::timeline::NAME_EVENT,
            json!({"name":"last"}),
        ),
        (
            "bound",
            "b",
            crate::timeline::SHELL_BINDING_EVENT,
            json!({"workspace":"/old"}),
        ),
        (
            "shell",
            "a",
            crate::timeline::SHELL_BINDING_EVENT,
            json!({"workspace":"/shell"}),
        ),
    ] {
        db.append_trusted_event(Event::from_draft(
            key,
            42,
            DraftEvent {
                event_type: kind.to_owned(),
                source: "test".to_owned(),
                payload: payload.as_object().unwrap().clone(),
                session_id: Some(id.to_owned()),
                run_id: None,
                turn_id: None,
                caused_by: None,
                idempotency_key: None,
            },
        ))
        .unwrap();
    }
    assert_eq!(
        db.list_session_previews().unwrap(),
        previews_from_journal(&Projection::new(&db)).unwrap()
    );
    let index = session_index(&db, |rev| Some(PathBuf::from(rev))).unwrap();
    let [b, z, shell] = index.as_slice() else {
        panic!("{index:?}")
    };
    assert_eq!(b.workspace, Some(PathBuf::from("rev-1")));
    assert_eq!(z.latest_cursor, before);
    assert_eq!(z.name.as_deref(), Some("last"));
    assert_eq!(z.preview.as_deref(), Some("input 0"));
    assert_eq!(z.turns, 2);
    assert_eq!(z.workspace, Some(PathBuf::from("rev-0")));
    assert_eq!(shell.turns, 0);
    assert_eq!(shell.workspace, Some(PathBuf::from("/shell")));
}
