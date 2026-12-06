use clap::{Args, Subcommand, ValueEnum};
/// Arguments for `ansi new`.
#[derive(Debug, Args)]
pub struct NewArgs {
    #[command(subcommand)]
    pub command: NewCommand,
}

/// Authored artifact kinds created by `ansi new`.
#[derive(Debug, Subcommand)]
pub enum NewCommand {
    #[command(
        about = "Create a new agent Markdown manifest under agents/ (or ~/.ansi/agents/ with --global)",
        after_long_help = "Examples:\n  ansi new agent reviewer\n  ansi new agent reviewer --model claude --plugin gmail:read\n  ansi new agent nightly --schedule \"0 9 * * 1\"\n  ansi new agent triage --on github.issues --emits triage.done\n  ansi new agent worker --dir\n  ansi new agent default --global"
    )]
    Agent(NewAgentArgs),
    #[command(
        about = "Create a new skill under skills/<name>/SKILL.md (or ~/.ansi/skills/ with --global)",
        after_long_help = "Examples:\n  ansi new skill code-review\n  ansi new skill release --bin\n  ansi new skill notes --global"
    )]
    Skill(NewSkillArgs),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum AgentRunnerChoice {
    Native,
    Claude,
    Codex,
}

impl AgentRunnerChoice {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

#[derive(Debug, Args)]
pub struct NewAgentArgs {
    #[arg(
        value_name = "SLUG",
        help = "Agent slug (lowercase letters, digits, hyphens, underscores)"
    )]
    pub slug: String,
    #[arg(
        long,
        value_name = "TEXT",
        help = "Short description of what the agent does"
    )]
    pub description: Option<String>,
    #[arg(
        long,
        value_name = "PROFILE",
        help = "Named model profile from ansi.toml or ~/.ansi/models.toml"
    )]
    pub model: Option<String>,
    #[arg(long, value_enum, help = "Runner kind (defaults to native)")]
    pub runner: Option<AgentRunnerChoice>,
    #[arg(
        long,
        value_name = "CRON",
        help = "Cron schedule expression (repeatable)"
    )]
    pub schedule: Vec<String>,
    #[arg(
        long = "on",
        value_name = "EVENT",
        help = "Subscribe to an event type or glob (repeatable)"
    )]
    pub subscribes: Vec<String>,
    #[arg(
        long = "emits",
        value_name = "EVENT",
        help = "Declare an event type this agent publishes (repeatable)"
    )]
    pub publishes: Vec<String>,
    #[arg(
        long = "plugin",
        value_name = "NAME[:PERMS]",
        help = "Grant plugin permissions, e.g. gmail or gmail:read,write (repeatable)"
    )]
    pub plugins: Vec<String>,
    #[arg(
        long,
        value_name = "PARENT",
        help = "Inherit settings from another agent slug"
    )]
    pub extends: Option<String>,
    #[arg(
        long,
        help = "Create a directory-backed agent (agents/<slug>/AGENT.md with bin/, hooks/, skills/)"
    )]
    pub dir: bool,
    #[arg(
        long,
        help = "Create under ~/.ansi/agents/ instead of the current workspace"
    )]
    pub global: bool,
    #[arg(long, help = "Overwrite an existing agent manifest")]
    pub force: bool,
    #[arg(
        short = 'e',
        long,
        conflicts_with = "no_edit",
        help = "Open the created file in $VISUAL or $EDITOR"
    )]
    pub edit: bool,
    #[arg(
        long,
        conflicts_with = "edit",
        help = "Do not open $VISUAL or $EDITOR after creating the file"
    )]
    pub no_edit: bool,
}

#[derive(Debug, Args)]
pub struct NewSkillArgs {
    #[arg(
        value_name = "NAME",
        help = "Skill name (lowercase letters, digits, hyphens)"
    )]
    pub name: String,
    #[arg(
        long,
        value_name = "TEXT",
        help = "Short description of when this skill applies"
    )]
    pub description: Option<String>,
    #[arg(
        long,
        help = "Also create an executable starter helper under bin/<name>"
    )]
    pub bin: bool,
    #[arg(
        long,
        help = "Create under ~/.ansi/skills/ instead of the current workspace"
    )]
    pub global: bool,
    #[arg(long, help = "Overwrite an existing SKILL.md")]
    pub force: bool,
    #[arg(
        short = 'e',
        long,
        conflicts_with = "no_edit",
        help = "Open the created file in $VISUAL or $EDITOR"
    )]
    pub edit: bool,
    #[arg(
        long,
        conflicts_with = "edit",
        help = "Do not open $VISUAL or $EDITOR after creating the file"
    )]
    pub no_edit: bool,
}
