//! Declares the root command tree and the arguments shared across subcommands.

use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

use super::CliError;
use super::acp::AcpArgs;
use super::init::InitArgs;
use super::inspect::{JournalArgs, ListArgs, RenameArgs, ShowArgs};
use super::new::NewArgs;
use super::ninep::NinePArgs;
use super::ops::{AgentsArgs, EventsArgs, ModelsArgs};
use super::serve::{RestartArgs, ServeArgs};

const COMMAND_GROUPS: &[(&str, &[&str])] = &[
    (
        "Sessions & Interactive",
        &["run", "attach", "ls", "show", "rename", "history"],
    ),
    (
        "Background & Delegation",
        &["spawn", "send", "wait", "cancel"],
    ),
    (
        "Workspace & Plugins",
        &[
            "init", "new", "models", "agents", "plugins", "events", "doctor",
        ],
    ),
    ("Runtime & Tooling", &["runtime", "acp", "completions"]),
];

/// Builds the root clap [`clap::Command`] with grouped subcommand sections in
/// its help output while keeping [`Cli::command`] unaltered for shell
/// completion generation.
pub fn root_command() -> clap::Command {
    use std::fmt::Write as _;

    let cmd = <Cli as clap::CommandFactory>::command();
    let width = COMMAND_GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or(0);
    let mut groups = String::new();
    for (index, (heading, names)) in COMMAND_GROUPS.iter().enumerate() {
        if index > 0 {
            groups.push('\n');
        }
        let _ = writeln!(groups, "{heading}:");
        for name in *names {
            let about = cmd
                .find_subcommand(name)
                .and_then(clap::Command::get_about)
                .map(ToString::to_string)
                .unwrap_or_default();
            let _ = writeln!(groups, "  {name:<width$}  {about}");
        }
    }
    let template = format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{groups}\n{{all-args}}{{after-help}}"
    );
    cmd.help_template(template)
        .mut_subcommands(|sub| sub.hide(true))
}

#[derive(Debug, Parser)]
#[command(
    name = "ansi",
    version,
    about = "An inspectable agent in your shell, backed by a durable runtime",
    long_about = "ansi is a terminal agent for interactive and one-shot work.\n\nRun it without a prompt to start an interactive session in the current workspace, or provide a prompt for one submission. Every turn is recorded in the shared runtime database, so a session can be resumed, inspected turn by turn, and forked.",
    after_long_help = "Examples:\n  ansi\n  ansi 'Explain this repository'\n  ansi --connect tcp://127.0.0.1:5640 --agent reviewer 'Review changes'\n  ansi --connect ENDPOINT --help\n  ansi --continue\n  ansi --resume SESSION\n  ansi --agent map 'Refresh the map'\n\nModels:\n  Model profiles are read from ansi.toml in the workspace, then ~/.ansi/models.toml.\n\nEnvironment:\n  XDG_STATE_HOME    Holds interactive input history at $XDG_STATE_HOME/ansi/history [default: ~/.local/state]\n\nRun `ansi <COMMAND> --help` for command-specific workflows.",
    override_usage = "ansi [OPTIONS]\n       ansi [OPTIONS] 'PROMPT'\n       ansi <COMMAND> [OPTIONS]",
    subcommand_precedence_over_arg = true
)]
pub struct Cli {
    #[command(flatten)]
    pub shared: SharedArgs,
    #[command(subcommand)]
    pub command: Option<Command>,
    #[command(flatten)]
    pub session: CliSessionArgs,
}

/// Options every command accepts before its own.
#[derive(Debug, Args)]
pub struct SharedArgs {
    #[arg(
        short = 'C',
        long,
        value_name = "PATH",
        help_heading = "Environment",
        help = "Select the workspace without changing the invoking shell directory"
    )]
    pub workspace: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PATH",
        help_heading = "Sessions",
        help = "Override the default $HOME/.ansi/ansi.sqlite runtime database"
    )]
    pub session_store: Option<PathBuf>,
}

impl SharedArgs {
    /// The runtime database this invocation reads and writes: explicit flag,
    /// then `ANSI_SESSION_STORE`, then `$HOME/.ansi/ansi.sqlite`.
    pub fn database(&self) -> Result<PathBuf, CliError> {
        database_path(self.session_store.clone())
    }

    /// The selected workspace, canonicalized.
    pub fn workspace(&self) -> Result<PathBuf, CliError> {
        let path = self
            .workspace
            .as_deref()
            .unwrap_or_else(|| std::path::Path::new("."));
        std::fs::canonicalize(path).map_err(|error| {
            super::io_error(format!(
                "could not resolve workspace {}: {error}",
                path.display()
            ))
        })
    }
}

pub fn database_path(explicit: Option<PathBuf>) -> Result<PathBuf, CliError> {
    ansi_remote::local::database_path(explicit).map_err(super::usage_error)
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(about = "Inspect recorded human and agent commands without running a turn")]
    History(HistoryArgs),
    #[command(about = "Attach to a session’s conversation, or its VM shell with --shell")]
    Attach(AttachArgs),
    #[command(
        about = "Run Claude Code, Codex, or Bash interactively inside the sandboxed Plan 9 VM",
        long_about = "Launch Claude Code, Codex, or Bash directly inside the sandboxed Linux VM PTY with /workspace mounted read/write, unified /tools (MCP plugins), /skills, /sessions, and host-side LLM credential proxying (zero general network inside the VM).",
        after_long_help = "Examples:\n  ansi run claude\n  ansi run codex\n  ansi run bash\n  ansi run claude -- --model claude-sonnet-4-5"
    )]
    Run(RunArgs),
    #[command(about = "Start a new background agent session and print its ID")]
    Spawn(SpawnArgs),
    #[command(about = "Cancel active turns; use --cascade to include descendants")]
    Cancel(CancelArgs),
    #[command(about = "Wait for the latest turn in a session and print its answer")]
    Wait(SessionControlArgs),
    #[command(about = "Queue a follow-up in an existing session")]
    Send(SessionMessageArgs),
    #[command(
        about = "Generate a shell completion script",
        long_about = "Generate ansi command and option completions for a supported shell.",
        after_long_help = "Examples:\n  ansi completions bash > ~/.local/share/bash-completion/completions/ansi\n  ansi completions fish > ~/.config/fish/completions/ansi.fish\n  ansi completions zsh > ~/.zfunc/_ansi\n  ansi completions powershell > ansi.ps1\n\nBash scripts may also be loaded for the current shell with:\n  source <(ansi completions bash)"
    )]
    Completions(CompletionArgs),
    #[command(
        about = "Run an Agent Client Protocol (ACP v1) server on stdio",
        long_about = "Speak the Agent Client Protocol (ACP v1) as newline-delimited JSON-RPC 2.0 over stdin and stdout so external editors and terminal UIs (such as Zed, Toad, JetBrains, and Neovim) can drive ANSI sessions backed by the durable runtime."
    )]
    Acp(AcpArgs),
    #[command(
        about = "Manage the background runtime daemon, dispatch queue, and journal",
        long_about = "Start, inspect, restart, or stop the durable runtime daemon, inspect its dispatch queue, or export and import the hash-chained journal.",
        after_long_help = "Examples:\n  ansi runtime serve\n  ansi runtime status\n  ansi runtime stop\n  ansi runtime restart\n  ansi runtime queue\n  ansi runtime journal export > backup.jsonl"
    )]
    Runtime(RuntimeArgs),
    #[command(
        about = "List the sessions of this workspace, most recent first",
        after_long_help = "Examples:\n  ansi ls\n  ansi ls --children SESSION\n  ansi ls --json"
    )]
    Ls(ListArgs),
    #[command(
        about = "Replay a session, turn, model request, prompt graph, prompt diff, or command output",
        after_long_help = "Examples:\n  ansi show\n  ansi show SESSION\n  ansi show --last\n  ansi show request --last\n  ansi show prompts SESSION --turn 1\n  ansi show diff SESSION --steps 3 4\n  ansi show diff SESSION --instructions AGENT.md\n  ansi show output --last"
    )]
    Show(ShowArgs),
    #[command(
        about = "Name a session so it can be resumed by name",
        after_long_help = "Examples:\n  ansi rename SESSION NAME"
    )]
    Rename(RenameArgs),
    #[command(
        about = "Configure a model provider (~/.ansi/models.toml) or initialize ./ansi.toml",
        after_long_help = "Examples:\n  ansi init\n  ansi init --project\n  ansi init --provider anthropic --api-key-env ANTHROPIC_API_KEY\n  ansi init --provider openai-compatible --url http://127.0.0.1:11434 --model qwen3-coder"
    )]
    Init(InitArgs),
    #[command(
        about = "Create a new agent or skill from a validated starter template",
        after_long_help = "Examples:\n  ansi new agent reviewer\n  ansi new agent nightly --schedule \"0 9 * * 1\"\n  ansi new agent default --global\n  ansi new skill code-review"
    )]
    New(NewArgs),
    #[command(
        about = "List configured model profiles or verify them with doctor",
        after_long_help = "Examples:\n  ansi models\n  ansi models --json\n  ansi models doctor\n  ansi models doctor claude"
    )]
    Models(ModelsArgs),
    #[command(about = "List declared agents or render their event choreography graph")]
    Agents(AgentsArgs),
    #[command(about = "List, emit, tail, trace, or requeue journal events")]
    Events(EventsArgs),
    #[command(about = "Check workspace config, models, VM, agents, plugins, skills, and journal")]
    Doctor(JsonArgs),
    #[command(
        name = "9p",
        hide = true,
        about = "List, read, write, control, or follow files in the runtime's 9P namespace"
    )]
    NineP(NinePArgs),
    #[command(
        about = "Add, configure, inspect, and check external-service plugins",
        long_about = "Plugins package an MCP endpoint, tool permissions, declarative webhooks (POST /hooks/<name>), or supervised background listeners. Add any HTTP or stdio MCP server interactively without writing YAML, install local manifests, connect credentials once, inspect tools and permissions, or run live health checks; agents discover and invoke authorized MCP tools directly under /tools/<plugin>/.",
        after_long_help = "Examples:\n  ansi plugins add linear https://mcp.linear.app/mcp --read-only\n  ansi plugins add postgres --env DATABASE_URL -- npx -y @modelcontextprotocol/server-postgres\n  ansi plugins install ./plugins/my-api\n  ansi plugins list\n  ansi plugins show linear\n  ansi plugins show linear --all\n  ansi plugins configure linear\n  ansi plugins doctor\n  ansi plugins connect linear\n  ansi plugins connect my-api --token \"$API_TOKEN\"\n  ansi plugins default linear you@example.com\n  ansi plugins disconnect linear\n  ansi plugins remove linear"
    )]
    Plugins(super::plugins::PluginsArgs),
}

#[derive(Debug, Args)]
pub struct SessionControlArgs {
    #[arg(value_name = "SESSION", help = "Session name, ID, or unique prefix")]
    pub id: String,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CancelArgs {
    #[arg(value_name = "SESSION", help = "Session name, ID, or unique prefix")]
    pub id: String,
    #[arg(long, help = "Also cancel active turns in descendant sessions")]
    pub cascade: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SessionMessageArgs {
    #[arg(value_name = "SESSION")]
    pub session: String,
    #[arg(value_name = "TEXT")]
    pub text: String,
    #[arg(
        long,
        help = "Inject into the active turn before the next model step (queues if idle)"
    )]
    pub steer: bool,
}

#[derive(Debug, Args)]
pub struct AttachArgs {
    #[arg(
        value_name = "SESSION",
        help = "Session name, ID, or prefix (omit in a terminal to pick interactively)"
    )]
    pub session: Option<String>,
    #[arg(long, help = "Attach to the session's VM shell")]
    pub shell: bool,
}

/// Interactive harness supported by `ansi run`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub enum InteractiveRunner {
    Claude,
    Codex,
    Bash,
}

impl InteractiveRunner {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Bash => "bash",
        }
    }
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[arg(
        value_enum,
        value_name = "RUNNER",
        help = "Interactive harness to run in the VM PTY"
    )]
    pub runner: InteractiveRunner,
    #[arg(
        long,
        value_name = "SESSION",
        help = "Optional session ID to bind in the 9P namespace"
    )]
    pub session: Option<String>,
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "ARGS",
        help = "Extra arguments passed through to the runner command"
    )]
    pub args: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SpawnArgs {
    #[arg(value_name = "PROMPT")]
    pub prompt: String,
    #[arg(long)]
    pub name: Option<String>,
    #[arg(long)]
    pub agent: Option<String>,
    #[arg(long)]
    pub model: Option<String>,
}

#[derive(Debug, Args)]
pub struct HistoryArgs {
    #[arg(long, value_name = "OBJECT_ID", conflicts_with_all = ["session", "after"], help = "Read an immutable command or output record by its CAS address")]
    pub object: Option<String>,
    #[arg(
        long,
        value_name = "SESSION",
        help = "Session to inspect; defaults to ANSI_SESSION"
    )]
    pub session: Option<String>,
    #[arg(
        long,
        default_value_t = 0,
        help = "Return records after this journal cursor"
    )]
    pub after: u64,
    #[arg(
        long,
        help = "Print records as JSON, including provenance and execution identity"
    )]
    pub json: bool,
}

/// A command whose only option is JSON output.
#[derive(Debug, Args)]
pub struct JsonArgs {
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

/// `ansi runtime`: manage the runtime daemon, dispatch queue, and journal.
#[derive(Debug, Args)]
pub struct RuntimeArgs {
    #[command(subcommand)]
    pub command: RuntimeCommand,
}

#[derive(Debug, Subcommand)]
pub enum RuntimeCommand {
    #[command(
        about = "Run the runtime for this workspace's agents in the foreground",
        long_about = "Start the runtime over the shared database with the workspace's declared agents. Schedules fire, declared events route, and REPLs on this machine attach to it. Stop it with Ctrl-C or `ansi runtime stop`."
    )]
    Serve(ServeArgs),
    #[command(about = "Report whether a runtime is serving and what it runs")]
    Status(JsonArgs),
    #[command(about = "Stop the runtime serving this database")]
    Stop,
    #[command(
        about = "Hot-reload declared agents, event schemas, and schedules in a running runtime",
        long_about = "Reload the workspace's agents, event schemas, subscriptions, and schedules without restarting the runtime or its VM. In-flight turns and already-queued items stay pinned to their previous revision; future routed events and schedules use the new revision."
    )]
    Reload(JsonArgs),
    #[command(
        about = "Restart an existing runtime with this executable; leave a stopped runtime stopped",
        long_about = "Stop the runtime that serves this database and start it again with this executable. The store decides which release serves it, and a restart is what changes that: after it, every start uses the release of this executable, whatever client starts the runtime. A stopped runtime stays stopped, and its next start uses this executable. The restart first waits for the turns that run to reach a turn boundary: the runtime starts no new turn, except a delegated turn whose parent turn runs, and queued work runs after the restart. --within sets the limit of the wait; after it the turns are interrupted. --now does not wait. With --check, report what the restart would do and change nothing: the release that runs and the release of this executable, whether this executable builds the projections again, the journal level, whether you can go back to the release that runs, and the turns a restart waits for. With --with PATH, restart with another executable: a directory that contains ansi-runtime, or the path of ansi-runtime. That executable checks the restart first; when it cannot open the store, the runtime that runs continues. With --previous, go back to the release before the one that serves the store, from its kept executables; the same command goes forward again. When that release cannot read the store because the journal level went up, --previous shows the snapshot and what a return to it loses, and --previous --from-snapshot starts the release on the snapshot and moves the store as it is to one side.",
        after_long_help = "Examples:\n  ansi runtime restart --check\n  ansi runtime restart --check --json\n  ansi runtime restart\n  ansi runtime restart --within 10m\n  ansi runtime restart --now\n  ansi runtime restart --with ./target/release --check\n  ansi runtime restart --with ./target/release\n  ansi runtime restart --previous --check\n  ansi runtime restart --previous"
    )]
    Restart(RestartArgs),
    #[command(about = "List queue items and their status")]
    Queue(JsonArgs),
    #[command(
        about = "Export or import the hash-chained journal as JSONL",
        after_long_help = "Examples:\n  ansi runtime journal export > backup.jsonl\n  ansi runtime journal export --output backup.jsonl\n  ansi --session-store new.sqlite runtime journal import backup.jsonl\n  ansi --session-store new.sqlite runtime journal import < backup.jsonl"
    )]
    Journal(JournalArgs),
}

#[derive(Debug, Args)]
pub struct CompletionArgs {
    #[arg(
        value_enum,
        value_name = "SHELL",
        help = "Shell whose completion script to generate"
    )]
    pub shell: Shell,
}

/// Everything the root command accepts when it runs a session.
#[derive(Debug, Args)]
pub struct CliSessionArgs {
    #[arg(
        value_name = "PROMPT",
        help = "Prompt to run; omit for interactive mode",
        long_help = "Prompt to run; omit for interactive mode.\n\nA given prompt is the instruction; redirected stdin is collected separately as evidence (up to 1 MiB). Terminal stdin is never collected. Pass `-` or omit the prompt to use redirected stdin as the instruction. Ctrl-C cancels input collection."
    )]
    pub prompt: Option<String>,
    #[arg(
        long,
        value_name = "N",
        help_heading = "Agent behavior",
        help = "Limit model calls for one submission; unlimited when omitted"
    )]
    pub max_steps: Option<NonZeroUsize>,
    #[arg(
        long,
        value_name = "SLUG",
        help_heading = "Agent behavior",
        help = "Run as an agent declared in the workspace's agents directory"
    )]
    pub agent: Option<String>,
    #[arg(
        long,
        value_name = "PROFILE",
        help_heading = "Agent behavior",
        help = "Override the agent or default model with a named profile from ansi.toml or ~/.ansi/models.toml"
    )]
    pub model: Option<String>,
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "agent",
        help_heading = "Agent behavior",
        help = "Replace the built-in agent's instructions with the file's contents"
    )]
    pub instructions: Option<PathBuf>,
    #[arg(
        long,
        conflicts_with = "agent",
        help_heading = "Agent behavior",
        help = "Bypass any custom ~/.ansi/agents/default and run the built-in interactive agent"
    )]
    pub raw: bool,
    #[command(flatten)]
    pub persistence: PersistenceArgs,
    #[arg(
        long = "jsonl",
        help_heading = "Output",
        help = "Emit versioned newline-delimited runtime events"
    )]
    pub jsonl: bool,
}

/// Which session the run opens.
#[derive(Debug, Args)]
pub struct PersistenceArgs {
    #[arg(
        long,
        value_name = "SESSION",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with_all = ["ephemeral", "continue_session"],
        help_heading = "Sessions",
        help = "Resume a session by name, full or short ID (omit value in a terminal to pick interactively)"
    )]
    pub resume: Option<String>,
    #[arg(
        long = "continue",
        conflicts_with_all = ["ephemeral", "resume"],
        help_heading = "Sessions",
        help = "Resume the most recently active session in this workspace"
    )]
    pub continue_session: bool,
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with_all = ["ephemeral", "resume", "continue_session"],
        help_heading = "Sessions",
        help = "Name the new session so it can be resumed by name"
    )]
    pub name: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["session_store", "resume", "continue_session", "name"],
        help_heading = "Sessions",
        help = "Keep this run's sessions in a temporary database that is discarded on exit"
    )]
    pub ephemeral: bool,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use clap::CommandFactory as _;

    use super::{COMMAND_GROUPS, Cli, root_command};

    #[test]
    fn root_help_lists_every_subcommand_under_groups() {
        let raw = Cli::command();
        let real_subcommands: BTreeSet<&str> = raw
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
            .map(clap::Command::get_name)
            .collect();
        let grouped: BTreeSet<&str> = COMMAND_GROUPS
            .iter()
            .flat_map(|(_, names)| names.iter().copied())
            .collect();
        assert_eq!(
            real_subcommands, grouped,
            "COMMAND_GROUPS must match every visible subcommand in Command"
        );

        let mut command = root_command();
        let long_help = command.render_long_help().to_string();
        for expected in [
            "--resume [<SESSION>]",
            "--continue",
            "--ephemeral",
            "--max-steps",
            "--agent <SLUG>",
            "--model <PROFILE>",
            "--instructions <PATH>",
            "--jsonl",
            "Sessions & Interactive:",
            "Background & Delegation:",
            "Workspace & Plugins:",
            "Runtime & Tooling:",
            "Agent behavior:",
            "Sessions:",
            "Output:",
            "Environment:",
            "Examples:\n  ansi\n",
        ] {
            assert!(
                long_help.contains(expected),
                "missing {expected}\n{long_help}"
            );
        }
        assert!(
            !long_help.contains("\nCommands:\n"),
            "root help should not render a duplicate Commands: section:\n{long_help}"
        );
        for name in &real_subcommands {
            let needle = format!("  {name} ");
            assert!(
                long_help.contains(&needle),
                "subcommand `{name}` missing from grouped root help:\n{long_help}"
            );
        }

        assert!(!long_help.contains("  9p "), "{long_help}");
    }

    #[test]
    fn short_and_subcommand_help_keep_their_own_scope() {
        let help = |args: &[&str]| {
            let error = root_command().try_get_matches_from(args).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
            error.to_string()
        };
        let short_help = help(&["ansi", "-h"]);
        assert!(!short_help.contains("Examples:"), "{short_help}");
        assert!(!short_help.contains("  9p "), "{short_help}");
        let ninep = help(&["ansi", "9p", "--help"]);
        assert!(ninep.contains("follow"), "{ninep}");
        let completions_help = help(&["ansi", "completions", "--help"]);
        assert!(completions_help.contains("source <(ansi completions bash)"));
        assert!(
            !completions_help.contains("--workspace"),
            "{completions_help}"
        );
        assert!(
            !completions_help.contains("Sessions & Interactive:"),
            "{completions_help}"
        );

        let runtime_help = help(&["ansi", "runtime", "--help"]);
        for name in [
            "serve", "status", "stop", "reload", "restart", "queue", "journal",
        ] {
            assert!(
                runtime_help.contains(name),
                "runtime subcommand `{name}` missing from runtime help:\n{runtime_help}"
            );
        }
        assert!(!runtime_help.contains("--workspace"), "{runtime_help}");
    }

    #[test]
    fn spawn_accepts_only_its_three_root_overrides() {
        use crate::cli::{reject_non_spawn_run_options, reject_run_options};

        for (flag, value, allowed) in [
            ("--agent", "writer", true),
            ("--model", "local", true),
            ("--name", "reviewer", true),
            ("--max-steps", "3", false),
        ] {
            let parse = |command, arg| {
                root_command()
                    .try_get_matches_from(["ansi", flag, value, command, arg])
                    .unwrap()
            };
            let error = reject_run_options(&parse("completions", "bash")).unwrap_err();
            assert_eq!(error.exit_code(), 2, "{flag}");
            assert!(error.to_string().contains("session options"), "{flag}");
            let spawn = parse("spawn", "review");
            assert_eq!(
                reject_non_spawn_run_options(&spawn).is_ok(),
                allowed,
                "{flag}"
            );
        }
    }
}
