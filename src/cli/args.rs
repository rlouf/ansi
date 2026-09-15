//! Declares the root command tree and the arguments shared across subcommands.

use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

use super::CliError;
use super::inspect::{EventsArgs, SessionsArgs};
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

impl SharedArgs {
    /// The runtime database this invocation reads and writes.
    pub(super) fn database(&self) -> Result<PathBuf, CliError> {
        super::inspect::database_path(self.session_store.clone())
    }

    /// The selected workspace, canonicalized.
    pub(super) fn workspace(&self) -> Result<PathBuf, CliError> {
        super::inspect::canonical_workspace(self.workspace.as_deref())
    }
}

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    #[command(about = "Attach the conversational frontend to an existing session")]
    Repl(ReplArgs),
    #[command(about = "Attach your terminal to an existing VM Bash session")]
    Shell(TerminalArgs),
    #[command(about = "Emit integration for the current interactive zsh")]
    Init(InitArgs),
    #[command(about = "Inspect recorded human and agent commands without running a turn")]
    History(HistoryArgs),
    #[command(about = "List durable agent jobs across terminals")]
    Jobs(JsonArgs),
    #[command(about = "Follow a job and answer its pending questions")]
    Attach(AttachArgs),
    #[command(about = "Start a new background agent session and print its name")]
    Spawn(SpawnArgs),
    #[command(about = "Inspect a job's result, lineage, and worktree")]
    Show(JobArgs),
    #[command(about = "Wait for a durable job and return its answer and status")]
    Wait(JobArgs),
    #[command(about = "Cancel a job and all its descendants")]
    Cancel(JobArgs),
    #[command(about = "Queue a follow-up in a job's existing worktree")]
    Send(JobMessageArgs),
    #[command(about = "Ask the supervising human or agent a durable question")]
    Ask(AskArgs),
    #[command(about = "Answer a job's pending question")]
    Answer(JobMessageArgs),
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
        about = "Restart an existing runtime with this executable; leave a stopped runtime stopped"
    )]
    Restart,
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
pub(super) struct JobArgs {
    #[arg(id = "job_id", value_name = "JOB", help = "Job ID or unique prefix")]
    pub(super) id: String,
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(super) struct AttachArgs {
    #[arg(value_name = "SESSION")]
    pub(super) session: String,
    #[arg(long, help = "Attach to the session's VM shell")]
    pub(super) shell: bool,
}

#[derive(Debug, Args)]
pub(super) struct SpawnArgs {
    #[arg(value_name = "PROMPT")]
    pub(super) prompt: String,
    #[arg(long)]
    pub(super) name: Option<String>,
    #[arg(long)]
    pub(super) agent: Option<String>,
    #[arg(long)]
    pub(super) model: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct JobMessageArgs {
    #[arg(id = "job_id", value_name = "JOB", help = "Job ID or unique prefix")]
    pub(super) id: String,
    #[arg(value_name = "TEXT")]
    pub(super) text: String,
}

#[derive(Debug, Args)]
pub(super) struct AskArgs {
    #[arg(value_name = "QUESTION")]
    pub(super) question: String,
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

/// Everything the root command accepts when it runs a session.
#[derive(Debug, Args)]
pub(super) struct CliSessionArgs {
    #[arg(long, conflicts_with_all = ["attach", "shell_session", "new_session"], help_heading = "Runtime",
        help = "Run Bash in a shared Linux VM (Apple Silicon macOS or Linux with KVM); prepare it automatically on first use")]
    pub(super) vm: bool,
    #[arg(
        value_name = "PROMPT",
        help = "Prompt to run; omit for interactive mode",
        long_help = "Prompt to run; omit for interactive mode.\n\nA given prompt is the instruction; redirected stdin is collected separately as evidence (up to 1 MiB). Terminal stdin is never collected. Pass `-` or omit the prompt to use redirected stdin as the instruction. Ctrl-C cancels input collection."
    )]
    pub(super) prompt: Option<String>,
    #[arg(
        long,
        value_name = "N",
        help_heading = "Agent behavior",
        help = "Limit model calls for one submission; unlimited when omitted"
    )]
    pub(super) max_steps: Option<NonZeroUsize>,
    #[arg(
        long,
        value_name = "SLUG",
        help_heading = "Agent behavior",
        help = "Run as an agent declared in the workspace's agents directory"
    )]
    pub(super) agent: Option<String>,
    #[arg(
        long,
        value_name = "PROFILE",
        help_heading = "Agent behavior",
        help = "Override the agent or default model with a named profile from ansi.toml or ~/.ansi/models.toml"
    )]
    pub(super) model: Option<String>,
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "agent",
        help_heading = "Agent behavior",
        help = "Replace the built-in agent's instructions with the file's contents"
    )]
    pub(super) instructions: Option<PathBuf>,
    #[command(flatten)]
    pub(super) persistence: PersistenceArgs,
    #[arg(
        long = "jsonl",
        help_heading = "Output",
        help = "Emit versioned newline-delimited runtime events"
    )]
    pub(super) jsonl: bool,
    #[arg(long, hide = true, requires = "shell_workspace")]
    pub(super) shell_session: Option<String>,
    #[arg(long, hide = true, requires = "shell_session")]
    pub(super) shell_workspace: Option<PathBuf>,
    #[arg(long, hide = true, requires = "shell_session")]
    pub(super) shell_history_notice: Option<PathBuf>,
}

/// Which session the run opens.
#[derive(Debug, Args)]
pub(super) struct PersistenceArgs {
    #[arg(
        long = "new",
        conflicts_with_all = ["resume", "continue_session", "choose", "ephemeral", "name"],
        help_heading = "Sessions",
        help = "Start a fresh conversation in the integrated zsh; optionally provide a prompt"
    )]
    pub(super) new_session: bool,
    #[arg(
        long,
        value_name = "SESSION",
        conflicts_with_all = ["ephemeral", "continue_session"],
        help_heading = "Sessions",
        help = "Resume a session by its full or short ID"
    )]
    pub(super) resume: Option<String>,
    #[arg(
        long = "continue",
        conflicts_with_all = ["ephemeral", "resume"],
        help_heading = "Sessions",
        help = "Resume the most recently active session in this workspace"
    )]
    pub(super) continue_session: bool,
    #[arg(
        long,
        conflicts_with_all = ["ephemeral", "resume", "continue_session", "name", "jsonl"],
        help_heading = "Sessions",
        help = "Pick a session from a numbered list before starting"
    )]
    pub(super) choose: bool,
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["ephemeral", "resume", "continue_session"],
        help_heading = "Sessions",
        help = "Name the new session so it can be resumed by name"
    )]
    pub(super) name: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["session_store", "resume", "continue_session", "name", "choose"],
        help_heading = "Sessions",
        help = "Keep this run's sessions in a temporary database that is discarded on exit"
    )]
    pub(super) ephemeral: bool,
    #[arg(
        long,
        conflicts_with = "attach",
        help_heading = "Runtime",
        help = "Run the runtime in this process even if a server is serving the database"
    )]
    pub(super) local: bool,
    #[arg(
        long,
        value_name = "SOCKET",
        help_heading = "Runtime",
        help = "Attach to the server listening on this socket instead of the default"
    )]
    pub(super) attach: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub(super) struct TerminalArgs {
    #[arg(long, help = "Running agent session ID or unambiguous prefix")]
    pub(super) session: String,
}

/// `ansi repl` selects a served session and, optionally, the socket that serves it.
#[derive(Debug, clap::Args)]
pub(super) struct ReplArgs {
    #[arg(long, help = "Running agent session ID or unambiguous prefix")]
    pub(super) session: String,
    #[arg(
        long,
        value_name = "SOCKET",
        help = "Attach through this runtime socket instead of the local store's; the REPL then reads nothing from disk, so an ssh-forwarded socket suffices"
    )]
    pub(super) attach: Option<PathBuf>,
}
