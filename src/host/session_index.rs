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

/// What a session selector names among a set of sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    /// Exactly one session.
    Unique(String),
    /// More than one session, none of them by its exact id.
    Ambiguous,
    /// No session.
    None,
}

/// Resolves a selector the one way every lookup does: surrounding space is
/// ignored, an exact id wins, then a session's exact name, then an id prefix.
/// A name or prefix that fits more than one session is ambiguous, and an
/// empty selector names nothing.
pub fn select_session<'a>(
    sessions: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    selector: &str,
) -> Selection {
    let selector = selector.trim();
    if selector.is_empty() {
        return Selection::None;
    }
    let mut named = Vec::new();
    let mut prefixed = Vec::new();
    for (id, name) in sessions {
        if id == selector {
            return Selection::Unique(id.to_owned());
        }
        if name == Some(selector) {
            named.push(id);
        }
        if id.starts_with(selector) {
            prefixed.push(id);
        }
    }
    let mut matches = if named.is_empty() { prefixed } else { named };
    matches.dedup();
    match matches.as_slice() {
        [id] => Selection::Unique((*id).to_owned()),
        [] => Selection::None,
        _several => Selection::Ambiguous,
    }
}

#[cfg(test)]
mod tests {
    use super::{Selection, select_session};

    const SESSIONS: [(&str, Option<&str>); 3] = [
        ("session-abc", Some("tests")),
        ("session-abd", None),
        ("session-xyz", Some("session-ab")),
    ];

    #[test]
    fn an_exact_id_wins_then_a_name_then_a_unique_prefix() {
        assert_eq!(
            select_session(SESSIONS, " session-abd "),
            Selection::Unique("session-abd".into())
        );
        assert_eq!(
            select_session(SESSIONS, "session-ab"),
            Selection::Unique("session-xyz".into())
        );
        assert_eq!(
            select_session(SESSIONS, "session-x"),
            Selection::Unique("session-xyz".into())
        );
    }

    #[test]
    fn a_shared_prefix_is_ambiguous_and_nothing_is_none() {
        assert_eq!(select_session(SESSIONS, "session-a"), Selection::Ambiguous);
        assert_eq!(select_session(SESSIONS, "other"), Selection::None);
        assert_eq!(select_session(SESSIONS, "  "), Selection::None);
    }
}
