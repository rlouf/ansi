//! One line per session the runtime has a record of: what a picker, a
//! resume, or a lookup by name needs. It is computed in one pass beside
//! the journal, where every read is indexed, and served as the root file
//! `sessions/index`, so a client reads it as one file rather than walking
//! every session's directory one request at a time.

use std::path::PathBuf;

use ansi_dispatch::DispatchError;
use serde::{Deserialize, Serialize};

use super::Projection;
use super::journal_read::JournalRead;

/// One session as the index lists it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SessionIndexEntry {
    /// The session's id.
    pub id: String,
    /// The name it goes by, when it has one.
    #[serde(default)]
    pub name: Option<String>,
    /// The agent of its first turn; empty for a shell that only bound itself.
    #[serde(default)]
    pub agent: String,
    /// The revision its first turn pinned.
    #[serde(default)]
    pub revision_id: Option<String>,
    /// The first turn's input; none for a session without a turn.
    #[serde(default)]
    pub preview: Option<String>,
    /// How many turns it has.
    #[serde(default)]
    pub turns: usize,
    /// The cursor of its newest activity, naming aside; zero for none.
    #[serde(default)]
    pub latest_cursor: u64,
    /// Its workspace: the pinned revision's project root, or the shell's
    /// binding; none when the revision cannot be found.
    #[serde(default)]
    pub workspace: Option<PathBuf>,
}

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
    let mut entries = Vec::new();
    for (id, first) in projection.first_turns()? {
        let revision_id = first.project_revision().map(str::to_owned);
        entries.push(SessionIndexEntry {
            name: names.remove(&id),
            agent: first.target_agent().to_owned(),
            workspace: revision_id.as_deref().and_then(&mut workspace_of),
            revision_id,
            preview: Some(projection.turn_input(&first)?),
            turns: projection.turns(&id)?.len(),
            latest_cursor: projection.latest_cursor(&id)?,
            id,
        });
    }
    for (id, workspace) in projection.shell_bindings()? {
        if entries.iter().any(|entry| entry.id == id) {
            continue;
        }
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
