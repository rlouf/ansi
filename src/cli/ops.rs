use clap::{Args, Subcommand};
/// `ansi events`: list, emit, tail, trace, or requeue journal events.
#[derive(Debug, Args)]
pub struct EventsArgs {
    #[command(subcommand)]
    pub command: Option<EventsCommand>,
    #[arg(
        long = "type",
        value_name = "TYPE",
        help = "Keep events of exactly this type"
    )]
    pub event_type: Option<String>,
    #[arg(long, value_name = "SESSION", help = "Keep events on this session")]
    pub session: Option<String>,
    #[arg(
        long,
        value_name = "CURSOR",
        help = "Keep events strictly after this cursor"
    )]
    pub after: Option<u64>,
    #[arg(
        long,
        value_name = "N",
        default_value = "50",
        help = "Limit the number of events"
    )]
    pub limit: usize,
    #[arg(long, help_heading = "Output", help = "Print JSONL instead of text")]
    pub json: bool,
}

/// Subcommands under `ansi events`.
#[derive(Debug, Subcommand)]
pub enum EventsCommand {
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
pub struct EventsEmitArgs {
    #[arg(value_name = "TYPE", help = "Event type to emit, e.g. docs.sync")]
    pub event_type: String,
    #[arg(
        long,
        value_name = "JSON",
        default_value = "{}",
        help = "Event payload as a JSON object, or '-' to read from stdin"
    )]
    pub payload: String,
    #[arg(long, value_name = "KEY", help = "Optional idempotency key")]
    pub idempotency_key: Option<String>,
    #[arg(long, value_name = "SOURCE", help = "Override event source")]
    pub source: Option<String>,
    #[arg(
        long,
        value_name = "EVENT_ID",
        help = "Optional causal parent event id"
    )]
    pub caused_by: Option<String>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct EventsTailArgs {
    #[arg(
        long = "type",
        value_name = "PREFIX",
        help = "Keep events whose type starts with this prefix"
    )]
    pub type_prefix: Option<String>,
    #[arg(long, value_name = "CURSOR", help = "Start strictly after this cursor")]
    pub after: Option<u64>,
    #[arg(
        long,
        value_name = "N",
        default_value = "20",
        help = "Number of recent matching events to show initially"
    )]
    pub limit: usize,
    #[arg(short = 'f', long, help = "Follow new events as they commit")]
    pub follow: bool,
    #[arg(long, help_heading = "Output", help = "Print JSONL instead of text")]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct EventsTargetArgs {
    #[arg(value_name = "EVENT_ID", help = "Journal event id")]
    pub event_id: String,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct EventsDescendantsArgs {
    #[arg(value_name = "EVENT_ID", help = "Journal event id")]
    pub event_id: String,
    #[arg(
        long,
        value_name = "N",
        help = "Maximum number of descendants to return"
    )]
    pub limit: Option<usize>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct EventsRequeueArgs {
    #[arg(
        value_name = "QUEUE_ITEM_ID",
        help = "Terminal queue item id to requeue"
    )]
    pub queue_item_id: String,
    #[arg(
        long,
        help = "Requeue even if an unsafe_to_retry effect is started or ambiguous"
    )]
    pub force: bool,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

/// `ansi models`: list configured model profiles or verify them with `doctor`.
#[derive(Debug, Args)]
pub struct ModelsArgs {
    #[command(subcommand)]
    pub command: Option<ModelsCommand>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

/// Subcommands under `ansi models`.
#[derive(Debug, Subcommand)]
pub enum ModelsCommand {
    #[command(
        about = "Verify model configuration, credentials, and live endpoint reachability",
        after_long_help = "Examples:\n  ansi models doctor\n  ansi models doctor claude\n  ansi models doctor --json"
    )]
    Doctor(ModelsDoctorArgs),
}

#[derive(Debug, Args)]
pub struct ModelsDoctorArgs {
    #[arg(
        value_name = "PROFILE",
        help = "Verify only this named profile (checks all resolved profiles when omitted)"
    )]
    pub profile: Option<String>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

/// `ansi agents`: list declared agents or render their event choreography graph.
#[derive(Debug, Args)]
pub struct AgentsArgs {
    #[command(subcommand)]
    pub command: Option<AgentsCommand>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum AgentsCommand {
    #[command(about = "Render the event choreography graph across agents and adapters")]
    Graph(AgentsGraphArgs),
}

#[derive(Debug, Args)]
pub struct AgentsGraphArgs {
    #[arg(
        long,
        conflicts_with = "json",
        help = "Emit Graphviz DOT instead of plain text"
    )]
    pub dot: bool,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub json: bool,
}
