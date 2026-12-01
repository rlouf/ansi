//! Formats the workspace and model header for interactive sessions.

use std::fmt;

/// The interactive session header: the workspace, then the model, agent,
/// and backend when they differ from the defaults.
pub struct TurnHeader {
    /// Workspace path shown at the start of the header.
    pub workspace: String,
    /// Optional non-default model profile label.
    pub model: Option<String>,
    /// Optional non-default agent slug.
    pub agent: Option<String>,
    /// Optional backend label (such as `"served"`).
    pub backend: Option<String>,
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
