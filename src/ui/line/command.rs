//! Describes interactive slash commands independently of parsing and rendering.
//!
//! [`MAGIC_COMMAND_SPECS`] is the one catalogue: parsing, `/help`, and tab
//! completion all read it, so a new command is one new entry. Help and quit
//! are UI-local and never reach the interpreter; every other entry lowers to
//! an [`InterpreterCommand`].

use crate::interpreter::InterpreterCommand;

use super::input::{MagicCommand, ParseReplInputError};

/// Identifies a slash command that can be entered at the interactive prompt.
///
/// # Examples
///
/// ```
/// use ansi::ui::line::MagicCommandName;
///
/// assert_eq!(MagicCommandName::Request.as_str(), "request");
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MagicCommandName {
    /// Displays command help.
    Help,
    /// Displays input history.
    History,
    /// Displays a numbered turn.
    Show,
    /// Displays complete captured command output.
    Output,
    /// Displays the current model context.
    Context,
    /// Displays discovered and selected skills.
    Skills,
    /// Displays or compares exact provider requests.
    Request,
    /// Displays the current workspace diff.
    Diff,
    /// Forks the session from a numbered turn.
    Fork,
    /// Lists known sessions.
    Sessions,
    /// Switches to a session.
    Switch,
    /// Names the current session.
    Name,
    /// Exits the REPL.
    Quit,
}

impl MagicCommandName {
    /// Returns the command name without its leading slash.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::ui::line::MagicCommandName;
    ///
    /// assert_eq!(MagicCommandName::History.as_str(), "history");
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Help => "help",
            Self::History => "history",
            Self::Show => "show",
            Self::Output => "output",
            Self::Context => "context",
            Self::Skills => "skills",
            Self::Request => "request",
            Self::Diff => "diff",
            Self::Fork => "fork",
            Self::Sessions => "sessions",
            Self::Switch => "switch",
            Self::Name => "name",
            Self::Quit => "quit",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CommandCategory {
    History,
    ModelContext,
    Workspace,
    Sessions,
    Other,
}

impl CommandCategory {
    const fn title(self) -> &'static str {
        match self {
            Self::History => "History",
            Self::ModelContext => "Model context",
            Self::Workspace => "Workspace",
            Self::Sessions => "Sessions",
            Self::Other => "Other",
        }
    }
}

type ArgumentParser = fn(&'static str, &[&str]) -> Result<MagicCommand, ParseReplInputError>;

#[derive(Clone, Copy)]
pub(super) struct MagicCommandSpec {
    command: MagicCommandName,
    usages: &'static [&'static str],
    summary: &'static str,
    details: &'static str,
    category: CommandCategory,
    parse: ArgumentParser,
}

impl MagicCommandSpec {
    pub(super) fn parse(&self, arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
        (self.parse)(self.command.as_str(), arguments)
    }
}

const MAGIC_COMMAND_SPECS: &[MagicCommandSpec] = &[
    MagicCommandSpec {
        command: MagicCommandName::History,
        usages: &["/history"],
        summary: "List numbered turns",
        details: "Lists the numbered inputs on the active session branch.",
        category: CommandCategory::History,
        parse: |name, arguments| no_arguments(name, arguments, InterpreterCommand::History),
    },
    MagicCommandSpec {
        command: MagicCommandName::Show,
        usages: &["/show TURN"],
        summary: "Replay a turn's full trace",
        details: "Replays the complete recorded trace for one numbered turn.",
        category: CommandCategory::History,
        parse: |name, arguments| turn_argument(name, arguments, InterpreterCommand::Show),
    },
    MagicCommandSpec {
        command: MagicCommandName::Output,
        usages: &["/output TURN"],
        summary: "Show complete captured command output",
        details: "Displays the complete captured stdout and stderr for one numbered turn.",
        category: CommandCategory::History,
        parse: |name, arguments| turn_argument(name, arguments, InterpreterCommand::Output),
    },
    MagicCommandSpec {
        command: MagicCommandName::Context,
        usages: &["/context"],
        summary: "Preview the next model context",
        details: "Prints the complete provider-request prefix that the next model turn would receive.",
        category: CommandCategory::ModelContext,
        parse: |name, arguments| no_arguments(name, arguments, InterpreterCommand::Context),
    },
    MagicCommandSpec {
        command: MagicCommandName::Skills,
        usages: &["/skills"],
        summary: "Inspect the skill catalog",
        details: "Displays discovered, active, shadowed, and invalid Agent Skills packages for this session.",
        category: CommandCategory::ModelContext,
        parse: |name, arguments| no_arguments(name, arguments, InterpreterCommand::Skills),
    },
    MagicCommandSpec {
        command: MagicCommandName::Request,
        usages: &["/request [TURN]", "/request diff BEFORE AFTER"],
        summary: "Inspect exact provider requests",
        details: "Shows the latest exact dispatched request, selects the latest attempt for one turn, or compares request components between two turns.",
        category: CommandCategory::ModelContext,
        parse: |_name, arguments| request_arguments(arguments),
    },
    MagicCommandSpec {
        command: MagicCommandName::Diff,
        usages: &["/diff"],
        summary: "Inspect uncommitted workspace changes",
        details: "Runs Git diff without consuming a numbered turn. Interactive terminals retain Git's pager and external-diff behavior.",
        category: CommandCategory::Workspace,
        parse: |name, arguments| no_arguments(name, arguments, InterpreterCommand::Diff),
    },
    MagicCommandSpec {
        command: MagicCommandName::Fork,
        usages: &["/fork TURN"],
        summary: "Fork the session from a turn",
        details: "Creates a new context branch from the selected turn while continuing to share the live workspace.",
        category: CommandCategory::Sessions,
        parse: |name, arguments| turn_argument(name, arguments, InterpreterCommand::Fork),
    },
    MagicCommandSpec {
        command: MagicCommandName::Sessions,
        usages: &["/sessions"],
        summary: "List sessions",
        details: "Lists sessions available for the current workspace and marks the active session.",
        category: CommandCategory::Sessions,
        parse: |name, arguments| no_arguments(name, arguments, InterpreterCommand::Sessions),
    },
    MagicCommandSpec {
        command: MagicCommandName::Switch,
        usages: &["/switch NAME_OR_ID"],
        summary: "Switch sessions",
        details: "Switches to a session selected by its name, full ID, or unique short ID.",
        category: CommandCategory::Sessions,
        parse: session_argument,
    },
    MagicCommandSpec {
        command: MagicCommandName::Name,
        usages: &["/name [NAME]"],
        summary: "Name the session",
        details: "Names the current session so it can be resumed or switched to by name; without an argument, clears the name.",
        category: CommandCategory::Sessions,
        parse: |_name, arguments| name_argument(arguments),
    },
    MagicCommandSpec {
        command: MagicCommandName::Help,
        usages: &["/help [COMMAND]"],
        summary: "Show command help",
        details: "Lists every interactive command or shows detailed help for one command.",
        category: CommandCategory::Other,
        parse: |_name, arguments| help_argument(arguments),
    },
    MagicCommandSpec {
        command: MagicCommandName::Quit,
        usages: &["/quit"],
        summary: "Exit",
        details: "Exits the interactive REPL. Ctrl-D exits from an empty prompt as well.",
        category: CommandCategory::Other,
        parse: quit_arguments,
    },
];

#[allow(clippy::manual_find)]
pub(super) fn spec_named(name: &str) -> Option<&'static MagicCommandSpec> {
    for spec in MAGIC_COMMAND_SPECS {
        if spec.command.as_str() == name {
            return Some(spec);
        }
    }
    None
}

/// Returns canonical slash-command completion candidates.
///
/// # Examples
///
/// ```
/// use ansi::ui::line::magic_command_completions;
///
/// let completions = magic_command_completions();
/// assert!(completions.contains(&"/request".to_owned()));
/// ```
#[must_use]
pub fn magic_command_completions() -> Vec<String> {
    let mut completions = Vec::new();
    for spec in MAGIC_COMMAND_SPECS {
        completions.push(format!("/{}", spec.command.as_str()));
    }
    completions
}

/// Renders general command help or detailed help for one command.
///
/// # Examples
///
/// ```
/// use ansi::ui::line::{MagicCommandName, magic_command_help};
///
/// assert!(magic_command_help(None).contains("/history"));
/// assert!(magic_command_help(Some(MagicCommandName::Request)).contains("BEFORE AFTER"));
/// ```
#[must_use]
pub fn magic_command_help(topic: Option<MagicCommandName>) -> String {
    let Some(topic) = topic else {
        return general_help();
    };
    let Some(spec) = spec_named(topic.as_str()) else {
        return general_help();
    };
    let mut help = spec.usages.join("\n");
    help.push_str("\n\n");
    help.push_str(spec.details);
    help
}

fn general_help() -> String {
    let mut help = String::from("Commands — these do not consume a turn\n");
    let categories = [
        CommandCategory::History,
        CommandCategory::ModelContext,
        CommandCategory::Workspace,
        CommandCategory::Sessions,
        CommandCategory::Other,
    ];
    for category in categories {
        help.push('\n');
        help.push_str(category.title());
        help.push('\n');
        for spec in MAGIC_COMMAND_SPECS {
            if spec.category != category {
                continue;
            }
            help.push_str(&format!("  {:<28} {}\n", spec.usages[0], spec.summary));
        }
    }
    help.push_str(
        "\nShell — these consume a turn\n\
         \n  !COMMAND                     Run with terminal I/O; output is not sent to the model\
         \n  !!COMMAND                    Run captured; output is sent to the model\
         \n  !                            Open an interactive subshell\
         \n\
         \nCtrl-C cancels active output · Ctrl-D exits · Tab completes commands",
    );
    help
}

fn help_argument(arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    if arguments.is_empty() {
        return Ok(MagicCommand::Help(None));
    }
    let [topic] = arguments else {
        return Err(ParseReplInputError::new(
            "`/help` accepts at most one command name",
        ));
    };
    let topic = topic.trim_start_matches('/');
    let Some(spec) = spec_named(topic) else {
        return Err(ParseReplInputError::new(format!(
            "unknown help topic `{topic}`; use `/help` to list commands"
        )));
    };
    Ok(MagicCommand::Help(Some(spec.command)))
}

fn request_arguments(arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    if arguments.is_empty() {
        return Ok(MagicCommand::Interpreter(InterpreterCommand::Request(None)));
    }
    if let [turn] = arguments {
        let Ok(turn) = turn.parse::<u64>() else {
            return Err(ParseReplInputError::new(format!(
                "invalid turn number `{turn}` for `/request`"
            )));
        };
        return Ok(MagicCommand::Interpreter(InterpreterCommand::Request(
            Some(turn),
        )));
    }
    if let ["diff", before, after] = arguments {
        let Ok(before) = before.parse::<u64>() else {
            return Err(ParseReplInputError::new(format!(
                "invalid turn number `{before}` for `/request diff`"
            )));
        };
        let Ok(after) = after.parse::<u64>() else {
            return Err(ParseReplInputError::new(format!(
                "invalid turn number `{after}` for `/request diff`"
            )));
        };
        return Ok(MagicCommand::Interpreter(InterpreterCommand::RequestDiff {
            before,
            after,
        }));
    }
    Err(ParseReplInputError::new(
        "`/request` accepts no arguments, one turn, or `diff BEFORE AFTER`",
    ))
}

fn no_arguments(
    name: &str,
    arguments: &[&str],
    command: InterpreterCommand,
) -> Result<MagicCommand, ParseReplInputError> {
    if arguments.is_empty() {
        return Ok(MagicCommand::Interpreter(command));
    }
    Err(ParseReplInputError::new(format!(
        "`/{name}` does not accept arguments"
    )))
}

fn quit_arguments(name: &str, arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    if arguments.is_empty() {
        return Ok(MagicCommand::Quit);
    }
    Err(ParseReplInputError::new(format!(
        "`/{name}` does not accept arguments"
    )))
}

fn turn_argument(
    name: &str,
    arguments: &[&str],
    command: fn(u64) -> InterpreterCommand,
) -> Result<MagicCommand, ParseReplInputError> {
    let [turn] = arguments else {
        return Err(ParseReplInputError::new(format!(
            "`/{name}` requires one turn number"
        )));
    };
    let Ok(turn) = turn.parse::<u64>() else {
        return Err(ParseReplInputError::new(format!(
            "invalid turn number `{turn}` for `/{name}`"
        )));
    };
    Ok(MagicCommand::Interpreter(command(turn)))
}

fn name_argument(arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    let name = if arguments.is_empty() {
        None
    } else {
        Some(arguments.join(" "))
    };
    Ok(MagicCommand::Interpreter(InterpreterCommand::Name(name)))
}

fn session_argument(name: &str, arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    let [session] = arguments else {
        return Err(ParseReplInputError::new(format!(
            "`/{name}` requires one session name or ID"
        )));
    };
    Ok(MagicCommand::Interpreter(InterpreterCommand::Switch(
        (*session).to_owned(),
    )))
}
