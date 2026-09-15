//! Formats session listings.

/// One session as `ansi sessions list` shows it.
#[derive(Clone, Debug)]
pub(crate) struct SessionRow {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) agent: String,
    pub(crate) turns: usize,
    pub(crate) preview: String,
    pub(crate) latest_cursor: u64,
}

/// Formats one row: the name and id, the agent, the turn count, and the
/// first line of the opening prompt.
pub(crate) fn session_line(session: &SessionRow) -> String {
    let turns = if session.turns == 1 { "turn" } else { "turns" };
    let label = match &session.name {
        Some(name) => format!("{name}  {}", session.id),
        None => session.id.clone(),
    };
    format!(
        "{label}  {}  {} {turns}  {}",
        session.agent,
        session.turns,
        session.preview.lines().next().unwrap_or_default()
    )
}
