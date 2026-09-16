//! Formats the workspace and model header for interactive sessions.

use std::fmt;

/// The interactive session header: the workspace, then the model, agent,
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
