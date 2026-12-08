use clap::{Args, Subcommand};
use std::path::PathBuf;
/// `ansi rename`: give one session a name.
#[derive(Debug, Args)]
pub struct RenameArgs {
    #[arg(value_name = "SESSION", help = "Session id, name, or unique id prefix")]
    pub session: String,
    #[arg(value_name = "NAME", help = "The new name")]
    pub name: String,
}

/// `ansi ls` output selection.
#[derive(Debug, Args, Default)]
pub struct ListArgs {
    #[arg(short, long, help = "List sessions across all workspaces")]
    pub all: bool,
    #[arg(
        long,
        value_name = "SESSION",
        help = "List direct child sessions of this session"
    )]
    pub children: Option<String>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

/// `ansi show`: one session, one turn, or one turn's request or output.
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ShowArgs {
    #[command(subcommand)]
    pub command: Option<ShowCommand>,
    #[arg(
        value_name = "SESSION",
        help = "Session id, name, or unique id prefix; defaults to the most recent session"
    )]
    pub session: Option<String>,
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "last",
        help = "Show one numbered submitted turn"
    )]
    pub turn: Option<u64>,
    #[arg(long, help = "Select the most recent submitted turn")]
    pub last: bool,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum ShowCommand {
    #[command(about = "Show the last model request a turn sent")]
    Request(ShowTurnArgs),
    #[command(about = "Show the prompt Merkle DAG across steps of a turn")]
    Prompts(ShowTurnArgs),
    #[command(
        about = "Compare prompt component hashes across steps or after an offline instructions edit"
    )]
    Diff(ShowDiffArgs),
    #[command(about = "Show captured shell-command output for a turn")]
    Output(ShowTurnArgs),
}

/// Turn-scoped `ansi show request` / `ansi show prompts` / `ansi show output` selection.
#[derive(Debug, Args)]
pub struct ShowTurnArgs {
    #[arg(
        value_name = "SESSION",
        help = "Session id, name, or unique id prefix; defaults to the most recent session"
    )]
    pub session: Option<String>,
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "last",
        help = "Show one numbered submitted turn"
    )]
    pub turn: Option<u64>,
    #[arg(long, help = "Select the most recent submitted turn (default)")]
    pub last: bool,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

/// Turn-scoped `ansi show diff` selection.
#[derive(Debug, Args)]
pub struct ShowDiffArgs {
    #[arg(
        value_name = "SESSION",
        help = "Session id, name, or unique id prefix; defaults to the most recent session"
    )]
    pub session: Option<String>,
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "last",
        help = "Inspect one numbered submitted turn"
    )]
    pub turn: Option<u64>,
    #[arg(long, help = "Select the most recent submitted turn (default)")]
    pub last: bool,
    #[arg(
        long,
        num_args = 2,
        value_names = ["A", "B"],
        conflicts_with_all = ["step", "instructions"],
        help = "Compare two 1-based model-call steps (defaults to the last two steps)"
    )]
    pub steps: Option<Vec<usize>>,
    #[arg(
        long,
        value_name = "N",
        help = "Select one 1-based model-call step to recompile offline (defaults to the last step)"
    )]
    pub step: Option<usize>,
    #[arg(
        long,
        value_name = "PATH",
        help = "Recompile offline with instructions from PATH instead of the recorded base prompt"
    )]
    pub instructions: Option<PathBuf>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

/// `ansi runtime journal`: export or import the hash-chained journal.
#[derive(Debug, Args)]
pub struct JournalArgs {
    #[command(subcommand)]
    pub command: JournalCommand,
}

#[derive(Debug, Subcommand)]
pub enum JournalCommand {
    #[command(about = "Export the verified journal-v0 chain as JSONL")]
    Export(JournalExportArgs),
    #[command(about = "Import a verified journal-v0 JSONL stream into an empty database")]
    Import(JournalImportArgs),
}

/// `ansi runtime journal export`: write verified journal-v0 JSONL to stdout or a file.
#[derive(Debug, Args)]
pub struct JournalExportArgs {
    #[arg(
        short = 'o',
        long,
        value_name = "PATH",
        help = "Write the JSONL export to this file instead of stdout"
    )]
    pub output: Option<PathBuf>,
}

/// `ansi runtime journal import`: load a verified journal-v0 JSONL stream into an empty database.
#[derive(Debug, Args)]
pub struct JournalImportArgs {
    #[arg(
        value_name = "PATH",
        help = "JSONL file to import; omit or pass `-` to read from stdin"
    )]
    pub input: Option<PathBuf>,
}
