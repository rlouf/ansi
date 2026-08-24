use std::path::PathBuf;

use clap::{Parser, Subcommand};

use super::{CliSessionArgs, CompletionArgs, SessionsArgs, SkillsArgs, StoreArgs};

#[derive(Debug, Parser)]
#[command(
    name = "ansi",
    version,
    about = "A terminal coding agent for interactive and one-shot work",
    long_about = "ANSI is a terminal coding agent for interactive and one-shot work.\n\nRun it without a prompt to start an interactive session, or provide a prompt for one submission. Administrative commands inspect sessions, skills, and the durable store without starting the agent.",
    after_long_help = "Examples:\n  ansi\n  ansi 'Explain this repository'\n  ansi --continue\n  ansi sessions list\n  ansi skills list\n\nRun `ansi <COMMAND> --help` for command-specific workflows.",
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

#[derive(Debug, clap::Args)]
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
        about = "Verify or rebuild the durable content store",
        long_about = "The durable store keeps canonical content-addressed session graphs and disposable event indexes. Verification is read-only and checks hashes, links, derivations, indexes, and session projections. Rebuilding replaces only disposable indexes derived from canonical graphs; it does not rewrite canonical objects.",
        after_long_help = "Examples:\n  ansi store verify\n  ansi store verify --json\n  ansi store rebuild\n\nRun verification first. Rebuild only when verification reports an index or projection problem."
    )]
    Store(StoreArgs),
    #[command(
        about = "Inspect and validate discovered Agent Skills packages",
        long_about = "Skills are instruction packages discovered from explicit roots, project roots, and global roots, in that precedence order. Selection filters the merged catalog: `project` excludes global skills, `global` selects global skills, and `only:NAME[,NAME...]` selects exact effective names.\n\nUse `list` to discover selected skills, `show` to inspect one, and `validate` to check a package in isolation. Activate a selected skill in a prompt with `$skill-name`.",
        after_long_help = "Examples:\n  ansi skills list\n  ansi skills list --skills project\n  ansi skills show review\n  ansi skills validate .ansi/skills/review\n  ansi '$review Check this change'\n\nDiscovery order:\n  1. Each --skill-dir PATH (highest precedence)\n  2. .ansi/skills and .agents/skills from the workspace to its Git root\n  3. $HOME/.ansi/skills and $HOME/.agents/skills"
    )]
    Skills(SkillsArgs),
}
