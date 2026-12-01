//! Formats session listings.

/// One session as `ansi sessions list` shows it.
#[derive(Clone, Debug)]
pub struct SessionRow {
    /// Stable session identifier.
    pub id: String,
    /// Optional human-assigned session name.
    pub name: Option<String>,
    /// Agent slug associated with the session.
    pub agent: String,
    /// Number of recorded turns in the session.
    pub turns: usize,
    /// Preview text from the session's opening prompt.
    pub preview: String,
    /// Latest journal cursor observed for this session.
    pub latest_cursor: u64,
}

/// Formats one row: the name and id, the agent, the turn count, and the
/// first line of the opening prompt.
pub fn session_line(session: &SessionRow) -> String {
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
