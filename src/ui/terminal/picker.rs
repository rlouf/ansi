//! The numbered session menu shown by `ansi --choose`.

use std::io;

/// One session as the menu and `ansi sessions list` show it.
#[derive(Clone, Debug)]
pub(crate) struct SessionRow {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) agent: String,
    pub(crate) turns: usize,
    pub(crate) preview: String,
    pub(crate) latest_cursor: u64,
}

/// What the person typed at the menu.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum SessionChoice {
    /// An empty answer: the first session listed.
    Default,
    /// A one-based position in the list.
    Number(usize),
    /// A session id, name, or id prefix.
    Selector(String),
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

/// Prints the numbered menu on `output` and reads one answer from `input`.
///
/// # Errors
///
/// Returns the I/O error of the stream that failed.
pub(crate) fn prompt_for_session(
    sessions: &[SessionRow],
    input: &mut dyn io::BufRead,
    output: &mut dyn io::Write,
) -> io::Result<SessionChoice> {
    writeln!(output, "Select a session:\n")?;
    for (index, session) in sessions.iter().enumerate() {
        writeln!(output, "  {}) {}", index + 1, session_line(session))?;
    }
    write!(output, "\nSession [1]: ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    let answer = answer.trim();
    if answer.is_empty() {
        return Ok(SessionChoice::Default);
    }
    let Ok(number) = answer.parse::<usize>() else {
        return Ok(SessionChoice::Selector(answer.to_owned()));
    };
    Ok(SessionChoice::Number(number))
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{SessionChoice, SessionRow, prompt_for_session};

    fn row(id: &str, name: Option<&str>) -> SessionRow {
        SessionRow {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            agent: "interactive".to_owned(),
            turns: 1,
            preview: "hello".to_owned(),
            latest_cursor: 0,
        }
    }

    fn prompt(answer: &str) -> (SessionChoice, String) {
        let sessions = [row("session-aaaa", Some("auth fix"))];
        let mut input = io::Cursor::new(answer.as_bytes().to_vec());
        let mut output = Vec::new();
        let choice = prompt_for_session(&sessions, &mut input, &mut output).unwrap();
        (choice, String::from_utf8(output).unwrap())
    }

    #[test]
    fn the_menu_numbers_sessions_and_shows_their_names() {
        let (choice, output) = prompt("1\n");
        assert_eq!(choice, SessionChoice::Number(1));
        assert!(output.contains("  1) auth fix  session-aaaa  interactive  1 turn  hello"));
        assert!(output.ends_with("Session [1]: "));
    }

    #[test]
    fn the_menu_distinguishes_defaults_numbers_and_selectors() {
        assert_eq!(prompt("\n").0, SessionChoice::Default);
        assert_eq!(prompt("  \n").0, SessionChoice::Default);
        assert_eq!(prompt("2\n").0, SessionChoice::Number(2));
        assert_eq!(
            prompt("auth fix\n").0,
            SessionChoice::Selector("auth fix".to_owned())
        );
    }
}
