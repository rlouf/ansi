//! Declares the root command tree and the arguments shared across subcommands.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

use super::inspect::{EventsArgs, SessionsArgs};
use super::repl::CliSessionArgs;
use super::serve::ServeArgs;

#[derive(Debug, Parser)]
#[command(
    name = "ansi",
    version,
    about = "An inspectable agent in your shell, backed by a durable runtime",
    long_about = "ansi is a terminal agent for interactive and one-shot work.\n\nRun it without a prompt to start an interactive session in the current workspace, or provide a prompt for one submission. Every turn is recorded in the shared runtime database, so a session can be resumed, inspected turn by turn, and forked.",
    after_long_help = "Examples:\n  ansi\n  ansi 'Explain this repository'\n  ansi --continue\n  ansi --resume SESSION\n  ansi --agent map 'Refresh the map'\n\nModels:\n  Model profiles are read from ansi.toml in the workspace, then ~/.ansi/models.toml.\n\nEnvironment:\n  XDG_STATE_HOME    Holds interactive input history at $XDG_STATE_HOME/ansi/history [default: ~/.local/state]\n\nRun `ansi <COMMAND> --help` for command-specific workflows.",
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
    #[command(about = "Emit integration for the current interactive zsh")]
    Init(InitArgs),
    #[command(about = "Inspect recorded human and agent commands without running a turn")]
    History(HistoryArgs),
    #[command(about = "Search and read the web through the current agent command's lease")]
    Web(super::shim::WebArgs),
    #[command(
        about = "Generate a shell completion script",
        long_about = "Generate ansi command and option completions for a supported shell.",
        after_long_help = "Examples:\n  ansi completions bash > ~/.local/share/bash-completion/completions/ansi\n  ansi completions fish > ~/.config/fish/completions/ansi.fish\n  ansi completions zsh > ~/.zfunc/_ansi\n  ansi completions powershell > ansi.ps1\n\nBash scripts may also be loaded for the current shell with:\n  source <(ansi completions bash)"
    )]
    Completions(CompletionArgs),
    #[command(
        about = "Run the runtime for this workspace's agents in the foreground",
        long_about = "Start the runtime over the shared database with the workspace's declared agents. Schedules fire, declared events route, and REPLs on this machine attach to it. Stop it with Ctrl-C or `ansi stop`."
    )]
    Serve(ServeArgs),
    #[command(about = "Report whether a runtime is serving and what it runs")]
    Status(StatusArgs),
    #[command(about = "Stop the runtime serving this database")]
    Stop,
    #[command(
        about = "List the sessions of this workspace or replay one",
        after_long_help = "Examples:\n  ansi sessions list\n  ansi sessions show SESSION\n  ansi sessions show SESSION --last\n  ansi sessions show SESSION --turn 2 --request"
    )]
    Sessions(SessionsArgs),
    #[command(about = "List the agents declared in this workspace")]
    Agents(JsonArgs),
    #[command(about = "List journal events, newest last")]
    Events(EventsArgs),
    #[command(about = "List queue items and their status")]
    Queue(JsonArgs),
    #[command(
        about = "Install, connect, and inspect external-service plugins",
        long_about = "Plugins make a service available to the model as a program in its shell, such as `gmail`. Install one, connect an account in the browser once, and the agent can use it. The program is not on your login shell's PATH; from the REPL, `!!gmail search 'is:unread'` runs it and shows the model the result.",
        after_long_help = "Examples:\n  ansi plugins install gmail\n  ansi plugins list\n  ansi plugins show gmail\n  ansi plugins connect gmail --account other@example.com\n  ansi plugins disconnect gmail\n  ansi plugins remove gmail"
    )]
    Plugins(super::plugins::PluginsArgs),
}

#[derive(Debug, Args)]
pub(super) struct InitArgs {
    #[arg(value_name = "SHELL", value_parser = ["zsh"])]
    pub(super) shell: String,
    #[arg(
        long,
        value_name = "SESSION",
        help = "Explicitly bind this shell to an existing session"
    )]
    pub(super) session: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct HistoryArgs {
    #[arg(long, value_name = "OBJECT_ID", conflicts_with_all = ["session", "after"], help = "Read an immutable command or output record by its CAS address")]
    pub(super) object: Option<String>,
    #[arg(
        long,
        value_name = "SESSION",
        help = "Session to inspect; defaults to ANSI_SESSION"
    )]
    pub(super) session: Option<String>,
    #[arg(
        long,
        default_value_t = 0,
        help = "Return records after this journal cursor"
    )]
    pub(super) after: u64,
    #[arg(
        long,
        help = "Print records as JSON, including provenance and execution identity"
    )]
    pub(super) json: bool,
}

/// A command whose only option is JSON output.
#[derive(Debug, Args)]
pub(super) struct JsonArgs {
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

/// `ansi status` output selection.
#[derive(Debug, Args)]
pub(super) struct StatusArgs {
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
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
