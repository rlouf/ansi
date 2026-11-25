//! Operational CLI subcommands for inspecting and steering an event-driven
//! `ansi` workspace: `events emit/tail/trace/root/descendants/requeue`,
//! `agents graph`, `blame <file>`, and `doctor`.
//!
//! Read-only commands open Dispatch read-only so they work even when no
//! runtime is serving; mutating commands (`emit`, `requeue`) and live
//! streaming (`tail --follow`) speak 9P to the runtime root.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::time::Duration;

use ansi_dispatch::{DeliveryStatus, Dispatch, QueueItemStatus};
use ansi_journal::{Event, EventFilter, HeadExpectation};
use clap::{Args, Subcommand};
use serde_json::{Map, Value, json};

use crate::host::project_config::ProjectConfig;
use crate::host::{Project, ProjectRevision};

use super::args::SharedArgs;
use super::inspect::open_dispatch;
use super::{CliError, OutputFormat, io_error, session_backend_error, usage_error};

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

pub(super) fn run_events_subcommand(
    command: EventsCommand,
    shared: SharedArgs,
) -> Result<u8, CliError> {
    match command {
        EventsCommand::Emit(args) => run_events_emit(args, shared),
        EventsCommand::Tail(args) => run_events_tail(args, shared),
        EventsCommand::Trace(args) => run_events_trace(args, shared),
        EventsCommand::Root(args) => run_events_root(args, shared),
        EventsCommand::Descendants(args) => run_events_descendants(args, shared),
        EventsCommand::Requeue(args) => run_events_requeue(args, shared),
    }
}

fn connect_root_client(shared: &SharedArgs) -> Result<ansi_ninep::Client, CliError> {
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    let socket = match super::session::served_socket(&database)? {
        Some(socket) => socket,
        None => super::serve::ensure_runtime(&workspace, &database)?,
    };
    ansi_ninep::Client::attach(&socket, "").map_err(session_backend_error)
}

fn run_events_emit(args: EventsEmitArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if args.event_type.trim().is_empty() {
        return Err(usage_error("event type must be non-empty"));
    }
    let payload: Value = serde_json::from_str(&args.payload)
        .map_err(|error| usage_error(format!("invalid --payload JSON: {error}")))?;
    let Some(payload) = payload.as_object() else {
        return Err(usage_error("--payload must be a JSON object"));
    };
    let mut request = Map::new();
    request.insert("type".to_owned(), Value::String(args.event_type.clone()));
    request.insert("payload".to_owned(), Value::Object(payload.clone()));
    if let Some(source) = args.source {
        request.insert("source".to_owned(), Value::String(source));
    }
    if let Some(key) = args.idempotency_key {
        request.insert("idempotency_key".to_owned(), Value::String(key));
    }
    if let Some(caused_by) = args.caused_by {
        request.insert("caused_by".to_owned(), Value::String(caused_by));
    }
    let mut line = serde_json::to_vec(&Value::Object(request)).map_err(io_error)?;
    line.push(b'\n');

    let mut client = connect_root_client(&shared)?;
    let reply_bytes = client
        .call("journal/publish", &line)
        .map_err(session_backend_error)?;
    let reply: Value = serde_json::from_slice(&reply_bytes).map_err(io_error)?;
    if args.json {
        println!("{}", serde_json::to_string(&reply).map_err(io_error)?);
    } else {
        let event_id = reply["event_id"].as_str().unwrap_or_default();
        let routes = reply["route_count"].as_u64().unwrap_or(0);
        println!(
            "emitted {event_id}  type={}  routes={routes}",
            args.event_type
        );
    }
    Ok(0)
}

fn run_events_tail(args: EventsTailArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    let prefix = args.type_prefix.as_deref();
    let mut last_cursor = args.after.unwrap_or(0);

    let initial = if database.exists() {
        let dispatch = open_dispatch(&database)?;
        let filter = EventFilter {
            event_type_prefix: args.type_prefix.clone(),
            after_cursor: args.after,
            ..EventFilter::default()
        };
        let mut events = dispatch
            .list_events(&filter)
            .map_err(session_backend_error)?;
        if args.after.is_none() && events.len() > args.limit {
            let keep_from = events.len().saturating_sub(args.limit);
            events = events.split_off(keep_from);
        } else if args.after.is_some() && events.len() > args.limit {
            events.truncate(args.limit);
        }
        events
    } else {
        Vec::new()
    };

    {
        let mut stdout = io::stdout().lock();
        for event in &initial {
            if let Some(cursor) = event.cursor {
                last_cursor = last_cursor.max(cursor);
            }
            writeln!(
                stdout,
                "{}",
                serde_json::to_string(event).map_err(io_error)?
            )?;
        }
        stdout.flush()?;
    }

    if !args.follow {
        return Ok(0);
    }

    // If a runtime is serving, follow its live 9P `journal/stream`.
    if let Some(socket) = super::session::served_socket(&database)? {
        let mut client = ansi_ninep::Client::attach(&socket, "").map_err(session_backend_error)?;
        let fid = client
            .open_for_reading("journal/stream")
            .map_err(session_backend_error)?;
        let mut offset = last_cursor;
        let mut remainder = Vec::new();
        loop {
            let chunk = client
                .read_fid_at(&fid, offset)
                .map_err(session_backend_error)?;
            if chunk.is_empty() {
                break;
            }
            offset = offset.saturating_add(chunk.len() as u64);
            remainder.extend_from_slice(&chunk);
            while let Some(pos) = remainder.iter().position(|byte| *byte == b'\n') {
                let raw_line: Vec<u8> = remainder.drain(..=pos).collect();
                let line = std::str::from_utf8(&raw_line).map_err(io_error)?.trim();
                if line.is_empty() {
                    continue;
                }
                if let Some(prefix) = prefix
                    && let Ok(event) = serde_json::from_str::<Event>(line)
                    && !event.event_type.starts_with(prefix)
                {
                    continue;
                }
                let mut stdout = io::stdout().lock();
                writeln!(stdout, "{line}")?;
                stdout.flush()?;
            }
        }
        let _closed = client.close(fid);
        return Ok(0);
    }

    // Fallback when no runtime is serving: poll the database read-only.
    loop {
        if database.exists() {
            let dispatch = open_dispatch(&database)?;
            let events = dispatch
                .list_events(&EventFilter {
                    event_type_prefix: args.type_prefix.clone(),
                    after_cursor: Some(last_cursor),
                    limit: Some(128),
                    ..EventFilter::default()
                })
                .map_err(session_backend_error)?;
            if !events.is_empty() {
                let mut stdout = io::stdout().lock();
                for event in &events {
                    if let Some(cursor) = event.cursor {
                        last_cursor = last_cursor.max(cursor);
                    }
                    writeln!(
                        stdout,
                        "{}",
                        serde_json::to_string(event).map_err(io_error)?
                    )?;
                }
                stdout.flush()?;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn run_events_root(args: EventsTargetArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    let dispatch = open_dispatch(&database)?;
    let Some(root) = dispatch
        .causal_root(&args.event_id)
        .map_err(session_backend_error)?
    else {
        return Err(usage_error(format!("unknown event {:?}", args.event_id)));
    };
    if args.json {
        println!("{}", serde_json::to_string(&root).map_err(io_error)?);
    } else {
        println!(
            "{}  {}  source={}  cursor={}",
            root.id,
            root.event_type,
            root.source,
            root.cursor.unwrap_or(0)
        );
    }
    Ok(0)
}

fn run_events_descendants(args: EventsDescendantsArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    let dispatch = open_dispatch(&database)?;
    if dispatch
        .get_event(&args.event_id)
        .map_err(session_backend_error)?
        .is_none()
    {
        return Err(usage_error(format!("unknown event {:?}", args.event_id)));
    }
    let descendants = dispatch
        .causal_descendants(&args.event_id, args.limit)
        .map_err(session_backend_error)?;
    if args.json {
        println!("{}", serde_json::to_string(&descendants).map_err(io_error)?);
        return Ok(0);
    }
    let mut stdout = io::stdout().lock();
    for event in descendants {
        writeln!(
            stdout,
            "{}  {}  source={}  caused_by={}",
            event.id,
            event.event_type,
            event.source,
            event.caused_by.as_deref().unwrap_or("-")
        )?;
    }
    Ok(0)
}

fn run_events_trace(args: EventsTargetArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    let dispatch = open_dispatch(&database)?;
    let chain = dispatch
        .causal_chain(&args.event_id)
        .map_err(session_backend_error)?;
    let Some(root) = chain.first().cloned() else {
        return Err(usage_error(format!("unknown event {:?}", args.event_id)));
    };
    let descendants = dispatch
        .causal_descendants(&root.id, None)
        .map_err(session_backend_error)?;
    if args.json {
        let doc = json!({
            "target": args.event_id,
            "root": root,
            "chain": chain,
            "descendants": descendants,
        });
        println!("{}", serde_json::to_string(&doc).map_err(io_error)?);
        return Ok(0);
    }
    let mut children_by_parent: BTreeMap<String, Vec<&Event>> = BTreeMap::new();
    for event in &descendants {
        if let Some(parent) = &event.caused_by {
            children_by_parent
                .entry(parent.clone())
                .or_default()
                .push(event);
        }
    }
    let mut stdout = io::stdout().lock();
    let mut visited = BTreeSet::new();
    render_trace_node(
        &mut stdout,
        &root,
        0,
        &args.event_id,
        &children_by_parent,
        &mut visited,
    )?;
    Ok(0)
}

fn render_trace_node(
    out: &mut impl io::Write,
    event: &Event,
    depth: usize,
    target_id: &str,
    children_by_parent: &BTreeMap<String, Vec<&Event>>,
    visited: &mut BTreeSet<String>,
) -> Result<(), CliError> {
    if !visited.insert(event.id.clone()) {
        return Ok(());
    }
    let indent = "  ".repeat(depth);
    let marker = if event.id == target_id { "  <--" } else { "" };
    writeln!(
        out,
        "{indent}{}  {}  ({}){marker}",
        event.id, event.event_type, event.source
    )?;
    if let Some(children) = children_by_parent.get(&event.id) {
        for child in children {
            render_trace_node(
                out,
                child,
                depth + 1,
                target_id,
                children_by_parent,
                visited,
            )?;
        }
    }
    Ok(())
}

fn run_events_requeue(args: EventsRequeueArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let mut line = serde_json::to_vec(&json!({
        "queue_item_id": args.queue_item_id,
        "force": args.force,
    }))
    .map_err(io_error)?;
    line.push(b'\n');

    let mut client = connect_root_client(&shared)?;
    let reply_bytes = client
        .call("journal/requeue", &line)
        .map_err(session_backend_error)?;
    let reply: Value = serde_json::from_slice(&reply_bytes).map_err(io_error)?;
    if args.json {
        println!("{}", serde_json::to_string(&reply).map_err(io_error)?);
    } else {
        println!(
            "requeued {} (event {})",
            args.queue_item_id,
            reply["id"].as_str().unwrap_or_default()
        );
    }
    Ok(0)
}

pub(super) fn run_agents_graph(args: AgentsGraphArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let workspace = shared.workspace()?;
    let project = Project::open(&workspace).map_err(session_backend_error)?;
    let revision = project.revision().map_err(session_backend_error)?;
    let config = ProjectConfig::load(&workspace).map_err(session_backend_error)?;

    let mut events = BTreeSet::new();
    let mut edges: Vec<(String, String, &'static str)> = Vec::new();
    let mut agent_nodes = Vec::new();
    for agent in revision.agents().filter(|agent| agent.enabled) {
        agent_nodes.push(agent.slug.clone());
        for accepted in &agent.accepts {
            events.insert(accepted.clone());
            edges.push((
                format!("event:{accepted}"),
                format!("agent:{}", agent.slug),
                "accepts",
            ));
        }
        for published in &agent.publishes {
            events.insert(published.clone());
            edges.push((
                format!("agent:{}", agent.slug),
                format!("event:{published}"),
                "publishes",
            ));
        }
    }

    let mut adapter_nodes = Vec::new();
    for adapter in &config.adapters {
        adapter_nodes.push(adapter.id.clone());
        if let Ok(spec) = ansi_adapter::describe_adapter(adapter) {
            for (event_name, _schema) in spec.events.iter() {
                if spec.ingress_event(event_name) {
                    events.insert(event_name.to_owned());
                    edges.push((
                        format!("adapter:{}", adapter.id),
                        format!("event:{event_name}"),
                        "emits",
                    ));
                }
            }
            for op in spec.operations.keys() {
                events.insert(op.clone());
                edges.push((
                    format!("event:{op}"),
                    format!("adapter:{}", adapter.id),
                    "delivers",
                ));
            }
        }
    }

    if args.json {
        let edge_docs: Vec<Value> = edges
            .iter()
            .map(|(from, to, kind)| json!({"from": from, "to": to, "kind": kind}))
            .collect();
        let doc = json!({
            "revision_id": revision.revision_id(),
            "agents": agent_nodes,
            "adapters": adapter_nodes,
            "events": events,
            "edges": edge_docs,
        });
        println!("{}", serde_json::to_string(&doc).map_err(io_error)?);
        return Ok(0);
    }

    let mut stdout = io::stdout().lock();
    if args.dot {
        writeln!(stdout, "digraph ansi {{")?;
        for adapter in &adapter_nodes {
            writeln!(stdout, "  \"adapter:{adapter}\" [shape=box];")?;
        }
        for agent in &agent_nodes {
            writeln!(stdout, "  \"agent:{agent}\" [shape=ellipse];")?;
        }
        for event in &events {
            writeln!(stdout, "  \"event:{event}\" [shape=diamond];")?;
        }
        for (from, to, kind) in &edges {
            writeln!(stdout, "  \"{from}\" -> \"{to}\" [label=\"{kind}\"];")?;
        }
        writeln!(stdout, "}}")?;
        return Ok(0);
    }

    writeln!(stdout, "revision {}", revision.revision_id())?;
    if edges.is_empty() {
        writeln!(stdout, "(no event routes declared)")?;
        return Ok(0);
    }
    for (from, to, kind) in &edges {
        writeln!(stdout, "{from} --[{kind}]--> {to}")?;
    }
    Ok(0)
}

pub(super) fn run_blame(args: BlameArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let workspace = shared.workspace()?;
    let database = shared.database()?;
    let rel_path = normalize_relative_path(&workspace, &args.file)?;

    let mut delivery_matches = Vec::new();
    if database.exists() {
        let dispatch = open_dispatch(&database)?;
        for delivery in dispatch.list_deliveries().map_err(session_backend_error)? {
            let touched = delivery.files().iter().any(|path| path == &rel_path)
                || delivery
                    .conflict_paths()
                    .iter()
                    .any(|path| path == &rel_path);
            if !touched {
                continue;
            }
            let event = dispatch
                .get_event(delivery.event_id())
                .map_err(session_backend_error)?;
            let root = dispatch
                .causal_root(delivery.event_id())
                .map_err(session_backend_error)?;
            delivery_matches.push(json!({
                "delivery_id": delivery.delivery_id(),
                "status": delivery.status().to_string(),
                "agent": delivery.target_agent(),
                "session_id": delivery.session_id().map(ToString::to_string),
                "run_id": delivery.run_id().map(ToString::to_string),
                "event_id": delivery.event_id(),
                "event_type": event.as_ref().map(|e| e.event_type.as_str()),
                "event_source": event.as_ref().map(|e| e.source.as_str()),
                "causal_root": root.as_ref().map(|e| json!({"id": e.id, "type": e.event_type, "source": e.source})),
                "commit_sha": delivery.commit_sha(),
                "branch": delivery.branch(),
                "stage_path": delivery.stage_path(),
                "updated_at": delivery.updated_at(),
            }));
        }
    }

    let git_matches = git_blame_deliveries(&workspace, &rel_path);

    if args.json {
        let doc = json!({
            "file": rel_path,
            "deliveries": delivery_matches,
            "git_commits": git_matches,
        });
        println!("{}", serde_json::to_string(&doc).map_err(io_error)?);
        return Ok(0);
    }

    let mut stdout = io::stdout().lock();
    writeln!(stdout, "file {rel_path}")?;
    if delivery_matches.is_empty() && git_matches.is_empty() {
        writeln!(stdout, "no recorded ansi deliveries or git commits found")?;
        return Ok(0);
    }
    for entry in &delivery_matches {
        writeln!(
            stdout,
            "delivery {}  status={}  agent={}  event={} ({})  session={}  commit={}",
            entry["delivery_id"].as_str().unwrap_or_default(),
            entry["status"].as_str().unwrap_or_default(),
            entry["agent"].as_str().unwrap_or_default(),
            entry["event_id"].as_str().unwrap_or_default(),
            entry["event_type"].as_str().unwrap_or("-"),
            entry["session_id"].as_str().unwrap_or("-"),
            entry["commit_sha"].as_str().unwrap_or("-"),
        )?;
    }
    for commit in &git_matches {
        writeln!(
            stdout,
            "git {}  delivery={}  {}",
            commit["commit_sha"].as_str().unwrap_or_default(),
            commit["delivery_id"].as_str().unwrap_or("-"),
            commit["subject"].as_str().unwrap_or_default(),
        )?;
    }
    Ok(0)
}

fn normalize_relative_path(workspace: &Path, input: &Path) -> Result<String, CliError> {
    let relative = if input.is_absolute() {
        input
            .strip_prefix(workspace)
            .map_err(|_err| {
                usage_error(format!(
                    "path '{}' is outside workspace '{}'",
                    input.display(),
                    workspace.display()
                ))
            })?
            .to_path_buf()
    } else {
        input.to_path_buf()
    };
    let normalized = relative
        .to_string_lossy()
        .trim_start_matches("./")
        .replace('\\', "/");
    if normalized.is_empty() {
        return Err(usage_error("file path must not be empty"));
    }
    Ok(normalized)
}

fn git_blame_deliveries(workspace: &Path, rel_path: &str) -> Vec<Value> {
    let output = ProcessCommand::new("git")
        .args([
            "log",
            "-n",
            "20",
            "--format=%H%x1f%aI%x1f%s%x1f%(trailers:key=Ansi-Delivery,valueonly,separator=)",
            "--",
            rel_path,
        ])
        .current_dir(workspace)
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut commits = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\x1f').collect();
        if parts.len() < 4 {
            continue;
        }
        let delivery = parts[3].trim();
        commits.push(json!({
            "commit_sha": parts[0].trim(),
            "date": parts[1].trim(),
            "subject": parts[2].trim(),
            "delivery_id": (!delivery.is_empty()).then_some(delivery),
        }));
    }
    commits
}

pub(super) fn run_doctor(shared: SharedArgs, format: OutputFormat) -> Result<u8, CliError> {
    let workspace = shared.workspace()?;
    let database = shared.database()?;
    let mut checks: Vec<Value> = Vec::new();
    let mut has_error = false;

    let mut push = |name: &str, status: &str, detail: String| {
        if status == "error" {
            has_error = true;
        }
        checks.push(json!({
            "name": name,
            "status": status,
            "detail": detail,
        }));
    };

    // 1. Project config (ansi.toml).
    let config = match ProjectConfig::load(&workspace) {
        Ok(config) => {
            push(
                "config",
                "ok",
                format!(
                    "ansi.toml valid (adapters={}, webhooks={}, landing={})",
                    config.adapters.len(),
                    if config.webhooks.is_some() {
                        "enabled"
                    } else {
                        "off"
                    },
                    config.workspace.landing
                ),
            );
            Some(config)
        }
        Err(error) => {
            push("config", "error", error);
            None
        }
    };

    // 2. Agents and opt-in event schemas.
    if workspace.join("agents").exists() {
        match ProjectRevision::load(&workspace) {
            Ok(revision) => {
                let agent_count = revision.active_agents().len();
                let schema_count = revision.event_schemas().iter().count();
                push(
                    "agents",
                    "ok",
                    format!(
                        "{agent_count} enabled agent(s), {schema_count} event schema(s), revision {}",
                        revision.revision_id()
                    ),
                );
                doctor_agent_assets(revision.all_agent_assets(), &mut push);
            }
            Err(error) => {
                push("agents", "error", error.to_string());
            }
        }
    } else {
        push(
            "agents",
            "warn",
            "no agents/ directory in workspace (interactive built-in agent only)".to_owned(),
        );
    }

    // 2b. Optional user-global agents (~/.ansi/agents).
    match ProjectRevision::load_global_agents() {
        Ok(global) if !global.agents.is_empty() => {
            push(
                "global-agents",
                "ok",
                format!("{} global agent(s) in ~/.ansi/agents", global.agents.len()),
            );
            doctor_agent_assets(&global.assets, &mut push);
        }
        Ok(_) => {}
        Err(error) => {
            push("global-agents", "error", error.to_string());
        }
    }

    // 3. Configured adapters (--describe handshake).
    if let Some(config) = &config {
        for adapter in &config.adapters {
            let check_name = format!("adapter:{}", adapter.id);
            match ansi_adapter::describe_adapter(adapter) {
                Ok(spec) => {
                    let ingress_count = spec
                        .events
                        .iter()
                        .filter(|(name, _)| spec.ingress_event(name))
                        .count();
                    push(
                        &check_name,
                        "ok",
                        format!(
                            "ingress={ingress_count}, egress={}, http={}",
                            spec.operations.len(),
                            spec.http
                        ),
                    );
                }
                Err(error) => push(&check_name, "error", error.to_string()),
            }
        }
    }

    // 4. Database journal integrity, conflicted deliveries, dead-lettered items.
    if database.exists() {
        match Dispatch::open_read_only(&database) {
            Ok(dispatch) => {
                match dispatch.verify_journal(HeadExpectation::Unanchored) {
                    Ok(report) => push(
                        "journal",
                        "ok",
                        format!("verified {} journal event(s)", report.entries_checked),
                    ),
                    Err(error) => push("journal", "error", error.to_string()),
                }
                match dispatch.list_deliveries_by_status(DeliveryStatus::Conflicted) {
                    Ok(conflicted) if conflicted.is_empty() => {
                        push("deliveries", "ok", "no conflicted deliveries".to_owned());
                    }
                    Ok(conflicted) => {
                        let summary: Vec<String> = conflicted
                            .iter()
                            .map(|d| format!("{} ({})", d.delivery_id(), d.stage_path()))
                            .collect();
                        push(
                            "deliveries",
                            "warn",
                            format!(
                                "{} conflicted delivery(ies): {}",
                                conflicted.len(),
                                summary.join(", ")
                            ),
                        );
                    }
                    Err(error) => push("deliveries", "error", error.to_string()),
                }
                match dispatch.list_queue_items() {
                    Ok(items) => {
                        let dead = items
                            .iter()
                            .filter(|item| item.status() == QueueItemStatus::DeadLettered)
                            .count();
                        if dead == 0 {
                            push(
                                "queue",
                                "ok",
                                format!("{} queue item(s), 0 dead-lettered", items.len()),
                            );
                        } else {
                            push(
                                "queue",
                                "warn",
                                format!(
                                    "{dead} dead-lettered queue item(s); run `ansi events requeue <id>` to retry"
                                ),
                            );
                        }
                    }
                    Err(error) => push("queue", "error", error.to_string()),
                }
            }
            Err(error) => push("database", "error", error.to_string()),
        }
    } else {
        push(
            "database",
            "ok",
            format!("no runtime database yet at {}", database.display()),
        );
    }

    if format == OutputFormat::Json {
        let doc = json!({
            "ok": !has_error,
            "workspace": workspace,
            "database": database,
            "checks": checks,
        });
        println!("{}", serde_json::to_string(&doc).map_err(io_error)?);
    } else {
        let mut stdout = io::stdout().lock();
        for check in &checks {
            writeln!(
                stdout,
                "[{}] {}: {}",
                check["status"].as_str().unwrap_or("?"),
                check["name"].as_str().unwrap_or("?"),
                check["detail"].as_str().unwrap_or_default()
            )?;
        }
    }
    Ok(u8::from(has_error))
}

fn doctor_agent_assets(
    assets_by_slug: &BTreeMap<String, crate::host::project_revision::AgentAssets>,
    push: &mut impl FnMut(&str, &str, String),
) {
    for (slug, assets) in assets_by_slug {
        let mut missing_headers = Vec::new();
        for asset in assets
            .pre_command
            .iter()
            .chain(assets.post_command.iter())
            .chain(assets.pre_finish.iter())
            .chain(assets.bin.values())
        {
            if !crate::host::project_revision::assets::hook_has_valid_header(&asset.path) {
                missing_headers.push(asset.path.display().to_string());
            }
        }
        let hook_count =
            assets.pre_command.len() + assets.post_command.len() + assets.pre_finish.len();
        let check_name = format!("agent-assets:{slug}");
        if missing_headers.is_empty() {
            push(
                &check_name,
                "ok",
                format!(
                    "{} bin(s), {hook_count} hook(s), {} private skill root(s)",
                    assets.bin.len(),
                    assets.skill_roots.len()
                ),
            );
        } else {
            push(
                &check_name,
                "warn",
                format!(
                    "executable(s) missing #! shebang or binary header: {}",
                    missing_headers.join(", ")
                ),
            );
        }
    }
}
