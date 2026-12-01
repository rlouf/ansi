//! Operational CLI subcommands for inspecting and steering an event-driven
//! `ansi` workspace: `events`, `agents`, `blame <file>`, and `doctor`.
//!
//! Read-only commands open Dispatch read-only so they work even when no
//! runtime is serving; mutating commands (`emit`, `requeue`) and live
//! streaming (`tail --follow`) speak 9P to the runtime root.

mod events;
mod workspace;

use std::path::PathBuf;

use clap::{Args, Subcommand};

use super::args::SharedArgs;
use super::{CliError, session_backend_error};

pub(super) use events::run_events;
pub(super) use workspace::{run_agents, run_blame, run_doctor};

/// `ansi events`: list, emit, tail, trace, or requeue journal events.
#[derive(Debug, Args)]
pub(super) struct EventsArgs {
    #[command(subcommand)]
    pub(super) command: Option<EventsCommand>,
    #[arg(
        long = "type",
        value_name = "TYPE",
        help = "Keep events of exactly this type"
    )]
    pub(super) event_type: Option<String>,
    #[arg(long, value_name = "SESSION", help = "Keep events on this session")]
    pub(super) session: Option<String>,
    #[arg(
        long,
        value_name = "CURSOR",
        help = "Keep events strictly after this cursor"
    )]
    pub(super) after: Option<u64>,
    #[arg(
        long,
        value_name = "N",
        default_value = "50",
        help = "Limit the number of events"
    )]
    pub(super) limit: usize,
}

/// Subcommands under `ansi events`.
#[derive(Debug, Subcommand)]
pub(super) enum EventsCommand {
    #[command(about = "Emit an external event into the runtime journal")]
    Emit(EventsEmitArgs),
    #[command(about = "Tail journal events, optionally streaming live over 9P")]
    Tail(EventsTailArgs),
    #[command(about = "Show the causal event tree containing an event")]
    Trace(EventsTargetArgs),
    #[command(about = "Show the causal root event of an event")]
    Root(EventsTargetArgs),
    #[command(about = "List all causal descendants of an event in cursor order")]
    Descendants(EventsDescendantsArgs),
    #[command(about = "Re-enqueue a failed, cancelled, or dead-lettered queue item")]
    Requeue(EventsRequeueArgs),
}

#[derive(Debug, Args)]
pub(super) struct EventsEmitArgs {
    #[arg(value_name = "TYPE", help = "Event type to emit, e.g. docs.sync")]
    pub(super) event_type: String,
    #[arg(
        long,
        value_name = "JSON",
        default_value = "{}",
        help = "Event payload as a JSON object"
    )]
    pub(super) payload: String,
    #[arg(long, value_name = "KEY", help = "Optional idempotency key")]
    pub(super) idempotency_key: Option<String>,
    #[arg(long, value_name = "SOURCE", help = "Override event source")]
    pub(super) source: Option<String>,
    #[arg(
        long,
        value_name = "EVENT_ID",
        help = "Optional causal parent event id"
    )]
    pub(super) caused_by: Option<String>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(super) struct EventsTailArgs {
    #[arg(
        long = "type",
        value_name = "PREFIX",
        help = "Keep events whose type starts with this prefix"
    )]
    pub(super) type_prefix: Option<String>,
    #[arg(long, value_name = "CURSOR", help = "Start strictly after this cursor")]
    pub(super) after: Option<u64>,
    #[arg(
        long,
        value_name = "N",
        default_value = "20",
        help = "Number of recent matching events to show initially"
    )]
    pub(super) limit: usize,
    #[arg(short = 'f', long, help = "Follow new events as they commit")]
    pub(super) follow: bool,
}

#[derive(Debug, Args)]
pub(super) struct EventsTargetArgs {
    #[arg(value_name = "EVENT_ID", help = "Journal event id")]
    pub(super) event_id: String,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(super) struct EventsDescendantsArgs {
    #[arg(value_name = "EVENT_ID", help = "Journal event id")]
    pub(super) event_id: String,
    #[arg(
        long,
        value_name = "N",
        help = "Maximum number of descendants to return"
    )]
    pub(super) limit: Option<usize>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(super) struct EventsRequeueArgs {
    #[arg(
        value_name = "QUEUE_ITEM_ID",
        help = "Terminal queue item id to requeue"
    )]
    pub(super) queue_item_id: String,
    #[arg(
        long,
        help = "Requeue even if an unsafe_to_retry effect is started or ambiguous"
    )]
    pub(super) force: bool,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

/// `ansi agents`: list declared agents or render their event choreography graph.
#[derive(Debug, Args)]
pub(super) struct AgentsArgs {
    #[command(subcommand)]
    pub(super) command: Option<AgentsCommand>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

#[derive(Debug, Subcommand)]
pub(super) enum AgentsCommand {
    #[command(about = "Render the event choreography graph across agents and adapters")]
    Graph(AgentsGraphArgs),
}

#[derive(Debug, Args)]
pub(super) struct AgentsGraphArgs {
    #[arg(
        long,
        conflicts_with = "json",
        help = "Emit Graphviz DOT instead of plain text"
    )]
    pub(super) dot: bool,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

/// `ansi blame <FILE>`: trace which agent delivery, event, and session modified a file.
#[derive(Debug, Args)]
pub(super) struct BlameArgs {
    #[arg(
        value_name = "FILE",
        help = "Path to inspect relative to the workspace"
    )]
    pub(super) file: PathBuf,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

fn connect_root_client(shared: &SharedArgs) -> Result<ansi_ninep::Client, CliError> {
    let socket = super::ensure_runtime_socket(shared)?;
    ansi_ninep::Client::attach(&socket, "").map_err(session_backend_error)
}
