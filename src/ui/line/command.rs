//! Describes interactive host commands independently of parsing and rendering.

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

#[derive(Clone, Copy)]
struct MagicCommandSpec {
    command: MagicCommandName,
    usages: &'static [&'static str],
    summary: &'static str,
    details: &'static str,
    category: CommandCategory,
}

const MAGIC_COMMAND_SPECS: &[MagicCommandSpec] = &[
    MagicCommandSpec {
        command: MagicCommandName::History,
        usages: &["/history"],
        summary: "List numbered turns",
        details: "Lists the numbered inputs on the active session branch.",
        category: CommandCategory::History,
    },
    MagicCommandSpec {
        command: MagicCommandName::Show,
        usages: &["/show TURN"],
        summary: "Replay a turn's full trace",
        details: "Replays the complete recorded trace for one numbered turn.",
        category: CommandCategory::History,
    },
    MagicCommandSpec {
        command: MagicCommandName::Output,
        usages: &["/output TURN"],
        summary: "Show complete captured command output",
        details: "Displays the complete captured stdout and stderr for one numbered turn.",
        category: CommandCategory::History,
    },
    MagicCommandSpec {
        command: MagicCommandName::Context,
        usages: &["/context"],
        summary: "Preview the next model context",
        details: "Prints the complete provider-request prefix that the next model turn would receive.",
        category: CommandCategory::ModelContext,
    },
    MagicCommandSpec {
        command: MagicCommandName::Skills,
        usages: &["/skills"],
        summary: "Inspect the skill catalog",
        details: "Displays discovered, active, shadowed, and invalid Agent Skills packages for this session.",
        category: CommandCategory::ModelContext,
    },
    MagicCommandSpec {
        command: MagicCommandName::Request,
        usages: &["/request [TURN]", "/request diff BEFORE AFTER"],
        summary: "Inspect exact provider requests",
        details: "Shows the latest exact dispatched request, selects the latest attempt for one turn, or compares request components between two turns.",
        category: CommandCategory::ModelContext,
    },
    MagicCommandSpec {
        command: MagicCommandName::Diff,
        usages: &["/diff"],
        summary: "Inspect uncommitted workspace changes",
        details: "Runs Git diff without consuming a numbered turn. Interactive terminals retain Git's pager and external-diff behavior.",
        category: CommandCategory::Workspace,
    },
    MagicCommandSpec {
        command: MagicCommandName::Fork,
        usages: &["/fork TURN"],
        summary: "Fork the session from a turn",
        details: "Creates a new context branch from the selected turn while continuing to share the live workspace.",
        category: CommandCategory::Sessions,
    },
    MagicCommandSpec {
        command: MagicCommandName::Sessions,
        usages: &["/sessions"],
        summary: "List sessions",
        details: "Lists sessions available for the current workspace and marks the active session.",
        category: CommandCategory::Sessions,
    },
    MagicCommandSpec {
        command: MagicCommandName::Switch,
        usages: &["/switch NAME_OR_ID"],
        summary: "Switch sessions",
        details: "Switches to a session selected by its name, full ID, or unique short ID.",
        category: CommandCategory::Sessions,
    },
    MagicCommandSpec {
        command: MagicCommandName::Help,
        usages: &["/help [COMMAND]"],
        summary: "Show command help",
        details: "Lists every interactive command or shows detailed help for one command.",
        category: CommandCategory::Other,
    },
    MagicCommandSpec {
        command: MagicCommandName::Quit,
        usages: &["/quit"],
        summary: "Exit",
        details: "Exits the interactive REPL. Ctrl-D exits from an empty prompt as well.",
        category: CommandCategory::Other,
    },
];

#[allow(clippy::manual_find)]
pub(crate) fn magic_command_name(name: &str) -> Option<MagicCommandName> {
    for &MagicCommandSpec {
        command,
        usages: _,
        summary: _,
        details: _,
        category: _,
    } in MAGIC_COMMAND_SPECS
    {
        if command.as_str() == name {
            return Some(command);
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
    for &MagicCommandSpec {
        command,
        usages: _,
        summary: _,
        details: _,
        category: _,
    } in MAGIC_COMMAND_SPECS
    {
        completions.push(format!("/{}", command.as_str()));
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
    let Some(spec) = command_spec(topic) else {
        return general_help();
    };
    let MagicCommandSpec {
        command: _,
        usages,
        summary: _,
        details,
        category: _,
    } = spec;
    let mut help = usages.join("\n");
    help.push_str("\n\n");
    help.push_str(details);
    help
}

#[allow(clippy::manual_find)]
fn command_spec(command: MagicCommandName) -> Option<&'static MagicCommandSpec> {
    for spec in MAGIC_COMMAND_SPECS {
        let MagicCommandSpec {
            command: candidate,
            usages: _,
            summary: _,
            details: _,
            category: _,
        } = spec;
        if *candidate == command {
            return Some(spec);
        }
    }
    None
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
        for &MagicCommandSpec {
            command: _,
            usages,
            summary,
            details: _,
            category: command_category,
        } in MAGIC_COMMAND_SPECS
        {
            if command_category != category {
                continue;
            }
            help.push_str(&format!("  {:<28} {summary}\n", usages[0]));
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
