//! Declares the root command tree and the arguments shared across subcommands.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

use super::repl::CliSessionArgs;

#[derive(Debug, Parser)]
#[command(
    name = "ansi",
    version,
    about = "An inspectable agent REPL over a durable runtime",
    long_about = "ansi is a terminal agent for interactive and one-shot work.\n\nRun it without a prompt to start an interactive session in the current workspace, or provide a prompt for one submission. Every turn is recorded in the shared runtime database, so a session can be resumed, inspected turn by turn, and forked.",
    after_long_help = "Examples:\n  ansi\n  ansi 'Explain this repository'\n  ansi --continue\n  ansi --resume SESSION\n  ansi --agent map 'Refresh the map'\n\nModels:\n  Model profiles are read from zeta.toml in the workspace, then ~/.zeta/models.toml.\n\nEnvironment:\n  XDG_STATE_HOME    Holds interactive input history at $XDG_STATE_HOME/ansi/history [default: ~/.local/state]\n\nRun `ansi <COMMAND> --help` for command-specific workflows.",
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

/// Options every command accepts before its own.
#[derive(Debug, Args)]
pub(super) struct SharedArgs {
    #[arg(
        short = 'C',
        long,
        value_name = "PATH",
        help_heading = "Environment",
        help = "Select the workspace without changing the invoking shell directory"
    )]
    pub(super) workspace: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PATH",
        help_heading = "Sessions",
        help = "Override the default $HOME/.ansi/ansi.sqlite runtime database"
    )]
    pub(super) session_store: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    #[command(
        about = "Generate a shell completion script",
        long_about = "Generate ansi command and option completions for a supported shell.",
        after_long_help = "Examples:\n  ansi completions bash > ~/.local/share/bash-completion/completions/ansi\n  ansi completions fish > ~/.config/fish/completions/ansi.fish\n  ansi completions zsh > ~/.zfunc/_ansi\n  ansi completions powershell > ansi.ps1\n\nBash scripts may also be loaded for the current shell with:\n  source <(ansi completions bash)"
    )]
    Completions(CompletionArgs),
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
