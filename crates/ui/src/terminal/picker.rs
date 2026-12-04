//! Formats session listings as single lines or aligned tables.

use std::fmt::Write as _;

use unicode_width::UnicodeWidthStr as _;

/// One session as `ansi ls` shows it.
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

/// One complete row in the aligned `ansi ls` table.
#[derive(Clone, Debug)]
pub struct SessionTableRow {
    /// Core session metadata.
    pub session: SessionRow,
    /// Current lifecycle status (e.g. `idle`, `running`, `completed`).
    pub status: String,
    /// Optional parent session identifier for delegated child sessions.
    pub parent: Option<String>,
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

/// Formats sessions as an aligned column table, optionally applying restrained
/// ANSI color styling for interactive terminals.
#[must_use]
pub fn format_session_table(rows: &[SessionTableRow], styled: bool) -> String {
    if rows.is_empty() {
        return String::new();
    }
    struct Prepared<'a> {
        label_plain: String,
        label_styled: String,
        agent: &'a str,
        turns: String,
        preview: &'a str,
        status: &'a str,
        parent: Option<&'a str>,
    }

    let prepared: Vec<Prepared<'_>> = rows
        .iter()
        .map(|row| {
            let turns_unit = if row.session.turns == 1 {
                "turn"
            } else {
                "turns"
            };
            let turns = format!("{} {turns_unit}", row.session.turns);
            let (label_plain, label_styled) = match &row.session.name {
                Some(name) => {
                    let plain = format!("{name}  {}", row.session.id);
                    let styled_label = if styled {
                        format!("\x1b[1m{name}\x1b[0m  \x1b[2m{}\x1b[0m", row.session.id)
                    } else {
                        plain.clone()
                    };
                    (plain, styled_label)
                }
                None => (row.session.id.clone(), row.session.id.clone()),
            };
            let preview = row.session.preview.lines().next().unwrap_or_default();
            Prepared {
                label_plain,
                label_styled,
                agent: &row.session.agent,
                turns,
                preview,
                status: &row.status,
                parent: row.parent.as_deref(),
            }
        })
        .collect();

    let label_width = prepared
        .iter()
        .map(|row| row.label_plain.width())
        .max()
        .unwrap_or(0);
    let agent_width = prepared
        .iter()
        .map(|row| row.agent.width())
        .max()
        .unwrap_or(0);
    let turns_width = prepared
        .iter()
        .map(|row| row.turns.width())
        .max()
        .unwrap_or(0);
    let preview_width = prepared
        .iter()
        .map(|row| row.preview.width())
        .max()
        .unwrap_or(0);

    let mut out = String::new();
    for row in prepared {
        let label_pad = " ".repeat(label_width.saturating_sub(row.label_plain.width()));
        let agent_pad = " ".repeat(agent_width.saturating_sub(row.agent.width()));
        let turns_pad = " ".repeat(turns_width.saturating_sub(row.turns.width()));
        let preview_pad = " ".repeat(preview_width.saturating_sub(row.preview.width()));
        let status_text = format_status(row.status, styled);
        let _ = write!(
            out,
            "{}{label_pad}  {}{agent_pad}  {}{turns_pad}  {}{preview_pad}  {status_text}",
            row.label_styled, row.agent, row.turns, row.preview
        );
        if let Some(parent) = row.parent {
            if styled {
                let _ = write!(out, "  \x1b[2mparent: {parent}\x1b[0m");
            } else {
                let _ = write!(out, "  parent: {parent}");
            }
        }
        out.push('\n');
    }
    out
}

fn format_status(status: &str, styled: bool) -> String {
    if !styled {
        return status.to_owned();
    }
    let code = match status {
        "running" | "queued" | "waiting" => Some("\x1b[36m"),
        "idle" | "completed" => Some("\x1b[32m"),
        "failed" | "setup_failed" => Some("\x1b[31m"),
        "cancelled" => Some("\x1b[33m"),
        _ => None,
    };
    match code {
        Some(escape) => format!("{escape}{status}\x1b[0m"),
        None => status.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligns_multiple_sessions_and_preserves_plain_single_row_prefix() {
        let rows = vec![
            SessionTableRow {
                session: SessionRow {
                    id: "session-1".into(),
                    name: Some("auth fix".into()),
                    agent: "interactive".into(),
                    turns: 1,
                    preview: "remember pelican".into(),
                    latest_cursor: 2,
                },
                status: "idle".into(),
                parent: None,
            },
            SessionTableRow {
                session: SessionRow {
                    id: "session-200".into(),
                    name: None,
                    agent: "map".into(),
                    turns: 12,
                    preview: "refresh".into(),
                    latest_cursor: 1,
                },
                status: "running".into(),
                parent: Some("session-1".into()),
            },
        ];

        let plain = format_session_table(&rows, false);
        let lines: Vec<&str> = plain.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("auth fix  session-1  interactive  1 turn "));
        assert!(lines[0].contains("idle"));
        assert!(lines[1].contains("running  parent: session-1"));
        assert!(!plain.contains('\x1b'));
        // Verify agent column starts at the exact same offset on both rows.
        assert_eq!(lines[0].find("interactive"), lines[1].find("map"));

        let styled = format_session_table(&rows, true);
        assert!(styled.contains("\x1b[1mauth fix\x1b[0m"));
        assert!(styled.contains("\x1b[32midle\x1b[0m"));
        assert!(styled.contains("\x1b[36mrunning\x1b[0m"));
    }
}
