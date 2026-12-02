//! Maps edited lines to the commands exposed by the current session host.

use ansi_interpreter::{InterpreterCommand, InterpreterRequest};

/// Describes a parsed line's effect on the conversation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LineAction {
    /// Sends a request to the host.
    Submit(InterpreterRequest),
    /// Displays a notice before sending a request.
    NoticeAndSubmit {
        /// Explains how the input was interpreted.
        notice: String,
        /// Carries the request.
        request: InterpreterRequest,
    },
    /// Displays local help.
    ShowHelp(String),
    /// Leaves the editor.
    Quit,
}

/// Holds a model message or a local editor action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplInput {
    /// Sends a message to the model.
    Text(String),
    /// Performs a local action without consuming a turn.
    Action(LineAction),
}

impl ReplInput {
    /// Reports whether this input consumes a turn.
    pub const fn consumes_turn(&self) -> bool {
        match self {
            Self::Text(_) => true,
            Self::Action(
                LineAction::Submit(request) | LineAction::NoticeAndSubmit { request, .. },
            ) => request.consumes_turn(),
            Self::Action(LineAction::ShowHelp(_) | LineAction::Quit) => false,
        }
    }

    /// Converts the input to a host or editor action.
    pub fn into_action(self) -> LineAction {
        match self {
            Self::Text(text) => LineAction::Submit(InterpreterRequest::Text(text)),
            Self::Action(action) => action,
        }
    }
}

/// Describes an invalid editor command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseReplInputError(String);

impl std::fmt::Display for ParseReplInputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
impl std::error::Error for ParseReplInputError {}

/// Parses messages and the session commands currently supported by the host.
///
/// # Errors
///
/// Returns an error when a supported command has invalid arguments.
pub fn parse_input(input: &str) -> Result<Option<ReplInput>, ParseReplInputError> {
    let text = input.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let action = if text == "/quit" {
        LineAction::Quit
    } else if text == "/help" {
        LineAction::ShowHelp(
            "/model [PROFILE] shows or switches model · /diff shows workspace git diff · /compact [FOCUS] compacts history · /cost shows token usage\n\
             /skills lists skills · /fork TURN forks the conversation · /quit exits\n\
             Ctrl-C cancels active output or clears the draft · Ctrl-D exits · Tab completes input, or reveals the full running command"
                .into(),
        )
    } else if text == "/skills" {
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Skills))
    } else if text == "/diff" {
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Diff))
    } else if text == "/cost" {
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Cost))
    } else if text == "/model" || text.starts_with("/model ") {
        let profile = text.strip_prefix("/model").unwrap_or("").trim();
        let profile = if profile.is_empty() {
            None
        } else {
            if profile.split_whitespace().count() > 1 {
                return Err(ParseReplInputError(
                    "use /model or /model PROFILE with a single profile name".into(),
                ));
            }
            Some(profile.to_owned())
        };
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Model(
            profile,
        )))
    } else if text == "/compact" || text.starts_with("/compact ") {
        let focus = text.strip_prefix("/compact").unwrap_or("").trim();
        let focus = (!focus.is_empty()).then(|| focus.to_owned());
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Compact(
            focus,
        )))
    } else if text == "/fork" || text.starts_with("/fork ") {
        let turn = text
            .strip_prefix("/fork ")
            .unwrap_or("")
            .trim()
            .parse()
            .map_err(|_| {
                ParseReplInputError("use /fork TURN with a completed turn number".into())
            })?;
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Fork(turn)))
    } else {
        return Ok(Some(ReplInput::Text(input.to_owned())));
    };
    Ok(Some(ReplInput::Action(action)))
}

/// Returns completion candidates for supported editor commands.
pub fn magic_command_completions() -> Vec<String> {
    vec![
        "/help".into(),
        "/model".into(),
        "/diff".into(),
        "/compact".into(),
        "/cost".into(),
        "/skills".into(),
        "/fork".into(),
        "/quit".into(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_model_diff_compact_and_cost_commands() {
        assert_eq!(
            parse_input("/model").unwrap(),
            Some(ReplInput::Action(LineAction::Submit(
                InterpreterRequest::Command(InterpreterCommand::Model(None)),
            )))
        );
        assert_eq!(
            parse_input("/model fast").unwrap(),
            Some(ReplInput::Action(LineAction::Submit(
                InterpreterRequest::Command(InterpreterCommand::Model(Some("fast".into()))),
            )))
        );
        assert!(parse_input("/model fast extra").is_err());

        let diff = parse_input("/diff").unwrap().unwrap();
        assert!(!diff.consumes_turn());
        assert_eq!(
            diff.into_action(),
            LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Diff))
        );

        let cost = parse_input("/cost").unwrap().unwrap();
        assert!(!cost.consumes_turn());
        assert_eq!(
            cost.into_action(),
            LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Cost))
        );

        let compact = parse_input("/compact keep failing tests").unwrap().unwrap();
        assert!(compact.consumes_turn());
        assert_eq!(
            compact.into_action(),
            LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Compact(
                Some("keep failing tests".into()),
            )))
        );

        let completions = magic_command_completions();
        for cmd in ["/model", "/diff", "/compact", "/cost", "/skills", "/fork"] {
            assert!(completions.iter().any(|item| item == cmd), "missing {cmd}");
        }
    }
}
