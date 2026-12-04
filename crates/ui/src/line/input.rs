//! Maps edited lines to the commands exposed by the current session host.

use ansi_interpreter::{InterpreterCommand, InterpreterRequest, ShowTarget};

/// Describes a parsed line's effect on the conversation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LineAction {
    /// Sends a request to the host.
    Submit(InterpreterRequest),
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
            Self::Action(LineAction::Submit(request)) => request.consumes_turn(),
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
    } else if text.starts_with("/quit ") {
        return Err(ParseReplInputError("/quit takes no arguments".into()));
    } else if text == "/help" {
        LineAction::ShowHelp(
            "/show [TURN | output [TURN] | request [TURN]] inspects turns · /diff shows workspace git diff\n\
             /model [PROFILE] shows or switches model · /compact [FOCUS] compacts history · /cost shows token usage\n\
             /skills lists skills · /fork TURN forks the conversation · /quit exits\n\
             Tab completes /commands, $skills, @files, or expands running commands · Ctrl-T toggles live peek\n\
             Ctrl-O opens $VISUAL/$EDITOR · Ctrl-C cancels active output or clears the draft · Ctrl-D exits"
                .into(),
        )
    } else if text.starts_with("/help ") {
        return Err(ParseReplInputError("/help takes no arguments".into()));
    } else if text == "/show" || text.starts_with("/show ") {
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Show(
            parse_show_target(text.strip_prefix("/show").unwrap_or("").trim())?,
        )))
    } else if text == "/skills" {
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Skills))
    } else if text.starts_with("/skills ") {
        return Err(ParseReplInputError("/skills takes no arguments".into()));
    } else if text == "/diff" {
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Diff))
    } else if text.starts_with("/diff ") {
        return Err(ParseReplInputError("/diff takes no arguments".into()));
    } else if text == "/cost" {
        LineAction::Submit(InterpreterRequest::Command(InterpreterCommand::Cost))
    } else if text.starts_with("/cost ") {
        return Err(ParseReplInputError("/cost takes no arguments".into()));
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
        let usage = || ParseReplInputError("use /fork TURN with a completed turn number".into());
        let turn = parse_turn_number(text.strip_prefix("/fork").unwrap_or("").trim(), usage)?;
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
        "/show".into(),
        "/model".into(),
        "/diff".into(),
        "/compact".into(),
        "/cost".into(),
        "/skills".into(),
        "/fork".into(),
        "/quit".into(),
    ]
}

fn parse_show_target(args: &str) -> Result<ShowTarget, ParseReplInputError> {
    let usage = || {
        ParseReplInputError("use /show [TURN], /show output [TURN], or /show request [TURN]".into())
    };
    let parts: Vec<&str> = args.split_whitespace().collect();
    match parts.as_slice() {
        [] => Ok(ShowTarget::Turn(None)),
        ["output"] => Ok(ShowTarget::Output(None)),
        ["request"] => Ok(ShowTarget::Request(None)),
        ["output", turn] => Ok(ShowTarget::Output(Some(parse_turn_number(turn, usage)?))),
        ["request", turn] => Ok(ShowTarget::Request(Some(parse_turn_number(turn, usage)?))),
        [turn] => Ok(ShowTarget::Turn(Some(parse_turn_number(turn, usage)?))),
        _ => Err(usage()),
    }
}

fn parse_turn_number(
    raw: &str,
    usage: impl Fn() -> ParseReplInputError,
) -> Result<u64, ParseReplInputError> {
    let turn = raw.parse::<u64>().map_err(|_| usage())?;
    if turn == 0 {
        return Err(usage());
    }
    Ok(turn)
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
        for cmd in [
            "/show", "/model", "/diff", "/compact", "/cost", "/skills", "/fork",
        ] {
            assert!(completions.iter().any(|item| item == cmd), "missing {cmd}");
        }

        assert_eq!(
            parse_input("/show").unwrap(),
            Some(ReplInput::Action(LineAction::Submit(
                InterpreterRequest::Command(InterpreterCommand::Show(ShowTarget::Turn(None))),
            )))
        );
        assert_eq!(
            parse_input("/show 3").unwrap(),
            Some(ReplInput::Action(LineAction::Submit(
                InterpreterRequest::Command(InterpreterCommand::Show(ShowTarget::Turn(Some(3)))),
            )))
        );
        assert_eq!(
            parse_input("/show output").unwrap(),
            Some(ReplInput::Action(LineAction::Submit(
                InterpreterRequest::Command(InterpreterCommand::Show(ShowTarget::Output(None))),
            )))
        );
        assert_eq!(
            parse_input("/show output 2").unwrap(),
            Some(ReplInput::Action(LineAction::Submit(
                InterpreterRequest::Command(InterpreterCommand::Show(ShowTarget::Output(Some(2)))),
            )))
        );
        assert_eq!(
            parse_input("/show request 4").unwrap(),
            Some(ReplInput::Action(LineAction::Submit(
                InterpreterRequest::Command(InterpreterCommand::Show(ShowTarget::Request(Some(4)))),
            )))
        );
        assert!(parse_input("/show 0").is_err());
        assert!(parse_input("/show bogus").is_err());
        assert!(parse_input("/show output 1 extra").is_err());
        assert!(parse_input("/fork 0").is_err());
        assert!(parse_input("/diff extra").is_err());
        assert!(parse_input("/cost extra").is_err());
        assert!(parse_input("/skills extra").is_err());
        assert!(parse_input("/help extra").is_err());
        assert!(parse_input("/quit extra").is_err());
    }
}
