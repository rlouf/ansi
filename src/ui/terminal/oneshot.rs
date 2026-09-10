//! The text around a one-shot turn on a human terminal: the header above it
//! and the resume hint below it.

use std::fmt;
use std::io::{self, Write as _};

/// The line above a one-shot turn: the workspace, then the model, agent,
/// and backend when they differ from the defaults.
pub(crate) struct TurnHeader {
    pub(crate) workspace: String,
    pub(crate) model: Option<String>,
    pub(crate) agent: Option<String>,
    pub(crate) backend: Option<String>,
}

impl fmt::Display for TurnHeader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.workspace)?;
        for detail in [&self.model, &self.agent, &self.backend]
            .into_iter()
            .flatten()
        {
            write!(formatter, " · {detail}")?;
        }
        Ok(())
    }
}

/// Prints the header and the numbered prompt line that open a turn.
///
/// # Errors
///
/// Returns the stdout write error.
pub(crate) fn print_turn_opening(header: &TurnHeader, turn: u64, prompt: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{header}\n")?;
    writeln!(stdout, "{turn} │ {prompt}")?;
    stdout.flush()
}

/// Prints how to pick the session up again.
pub(crate) fn print_resume_guidance(session: &str) {
    println!("\nSession {session}.\nResume it with: ansi --resume {session}");
}

#[cfg(test)]
mod tests {
    use super::TurnHeader;

    #[test]
    fn the_header_lists_only_the_details_that_differ_from_defaults() {
        let header = TurnHeader {
            workspace: "/work".to_owned(),
            model: Some("fast".to_owned()),
            agent: None,
            backend: Some("served".to_owned()),
        };
        assert_eq!(header.to_string(), "/work · fast · served");
        let header = TurnHeader {
            workspace: "/work".to_owned(),
            model: None,
            agent: None,
            backend: None,
        };
        assert_eq!(header.to_string(), "/work");
    }
}
