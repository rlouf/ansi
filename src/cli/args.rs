//! Declares the root command tree and the arguments shared across subcommands.

use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

use crate::skill::{SkillCatalogSnapshot, SkillDiscoveryPolicy, SkillSelector, discover_skills};

use super::CliError;
use super::repl::CliSessionArgs;
use super::sessions::SessionsArgs;
use super::skills::{SkillsArgs, skill_usage};
use super::store::StoreArgs;

#[derive(Debug, Parser)]
#[command(
    name = "ansi",
    version,
    about = "A terminal coding agent for interactive and one-shot work",
    long_about = "ANSI is a terminal coding agent for interactive and one-shot work.\n\nRun it without a prompt to start an interactive session, or provide a prompt for one submission. Administrative commands inspect sessions, skills, and the durable store without starting the agent.",
    after_long_help = "Examples:\n  ansi\n  ansi 'Explain this repository'\n  ansi --continue\n  ansi sessions list\n  ansi skills list\n\nEnvironment:\n  PARALLEL_API_KEY  Enables the search_web and fetch_url tools; without it they return a configuration error\n  XDG_STATE_HOME    Holds interactive input history at $XDG_STATE_HOME/ansi/history [default: ~/.local/state]\n\nRun `ansi <COMMAND> --help` for command-specific workflows.",
    override_usage = "ansi [OPTIONS]\n       ansi [OPTIONS] 'PROMPT'\n       ansi <COMMAND> [OPTIONS]",
    subcommand_precedence_over_arg = true
)]
pub(super) struct Cli {
    #[command(flatten)]
    pub(super) shared: SharedArgs,
    #[command(subcommand)]
    pub(super) command: Option<Command>,
    #[command(flatten)]
    pub(super) session: CliSessionArgs,
}

#[derive(Debug, Args)]
pub(super) struct SharedArgs {
    #[arg(
        short = 'C',
        long,
        value_name = "PATH",
        help_heading = "Environment and integrations",
        help = "Select the workspace without changing the invoking shell directory"
    )]
    pub(super) workspace: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PATH",
        help_heading = "Sessions",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    pub(super) session_store: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    #[command(
        about = "Generate a shell completion script",
        long_about = "Generate ANSI command and option completions for a supported shell.",
        after_long_help = "Examples:\n  ansi completions bash > ~/.local/share/bash-completion/completions/ansi\n  ansi completions fish > ~/.config/fish/completions/ansi.fish\n  ansi completions zsh > ~/.zfunc/_ansi\n  ansi completions powershell > ansi.ps1\n\nBash scripts may also be loaded for the current shell with:\n  source <(ansi completions bash)"
    )]
    Completions(CompletionArgs),
    #[command(
        about = "List and manage sessions for the current workspace",
        long_about = "Sessions preserve agent conversations for one workspace. List them, inspect recorded turns and model requests, assign memorable names, or remove a session namespace without running a model.",
        after_long_help = "Examples:\n  ansi sessions list\n  ansi sessions show NAME\n  ansi sessions rename OLD NEW\n  ansi sessions delete NAME"
    )]
    Sessions(SessionsArgs),
    #[command(
        about = "Verify, rebuild, or prune the durable content store",
        long_about = "The durable store keeps canonical content-addressed session graphs and disposable event indexes. Verification is read-only and checks hashes, links, derivations, indexes, and session projections. Rebuilding replaces only disposable indexes derived from canonical graphs; it does not rewrite canonical objects. Pruning drops objects no branch head reaches and compacts the file.",
        after_long_help = "Examples:\n  ansi store verify\n  ansi store verify --json\n  ansi store rebuild\n  ansi store prune\n\nRun verification first. Rebuild only when verification reports an index or projection problem."
    )]
    Store(StoreArgs),
    #[command(
        about = "Inspect and validate discovered Agent Skills packages",
        long_about = "Skills are instruction packages discovered from explicit roots, project roots, and global roots, in that precedence order. Selection filters the merged catalog: `project` excludes global skills, `global` selects global skills, and `only:NAME[,NAME...]` selects exact effective names.\n\nUse `list` to discover selected skills, `show` to inspect one, and `validate` to check a package in isolation. Activate a selected skill in a prompt with `$skill-name`.",
        after_long_help = "Examples:\n  ansi skills list\n  ansi skills list --skills project\n  ansi skills show review\n  ansi skills validate .ansi/skills/review\n  ansi '$review Check this change'\n\nDiscovery order:\n  1. Each --skill-dir PATH (highest precedence)\n  2. .ansi/skills and .agents/skills from the workspace to its Git root\n  3. $HOME/.ansi/skills and $HOME/.agents/skills"
    )]
    Skills(SkillsArgs),
}

#[derive(Debug, Args)]
pub(super) struct CompletionArgs {
    #[arg(
        value_enum,
        value_name = "SHELL",
        help = "Shell whose completion script to generate"
    )]
    pub(super) shell: Shell,
}

#[derive(Debug, Args)]
pub(super) struct SkillDiscoveryArgs {
    #[arg(
        long,
        default_value = "all",
        value_name = "SELECTOR",
        help_heading = "Skills",
        help = "Select all, none, project, global, or exact only:NAME[,NAME...] skills"
    )]
    pub(super) skills: String,
    #[arg(
        long = "skill-dir",
        value_name = "PATH",
        help_heading = "Skills",
        help = "Add a discovery root before project and global roots; repeatable"
    )]
    pub(super) skill_dirs: Vec<PathBuf>,
}

impl SkillDiscoveryArgs {
    pub(super) fn selector(&self) -> Result<SkillSelector, CliError> {
        SkillSelector::parse(&self.skills).map_err(skill_usage)
    }

    pub(super) fn catalog(&self, workspace: &Path) -> Result<SkillCatalogSnapshot, CliError> {
        let selector = self.selector()?;
        let mut policy = SkillDiscoveryPolicy::default();
        for root in &self.skill_dirs {
            policy = policy.with_root(root.clone());
        }
        discover_skills(workspace, &policy, &selector).map_err(skill_usage)
    }
}
