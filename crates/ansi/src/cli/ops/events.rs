//! Event operational subcommands: `emit`, `tail`, `trace`, `root`, `descendants`, and `requeue`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, Read as _, Write as _};
use std::time::Duration;

use ansi_journal::{Event, EventFilter};
use serde_json::{Map, Value, json};

use crate::cli::args::SharedArgs;
use crate::cli::inspect::open_dispatch;
use crate::cli::{CliError, io_error, session_backend_error, usage_error};

use super::{
    EventsArgs, EventsCommand, EventsDescendantsArgs, EventsEmitArgs, EventsRequeueArgs,
    EventsTailArgs, EventsTargetArgs, connect_root_client,
};

pub(in crate::cli) fn run_events(args: EventsArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if let Some(command) = args.command {
        return match command {
            EventsCommand::Emit(args) => run_events_emit(args, shared),
            EventsCommand::Tail(args) => run_events_tail(args, shared),
            EventsCommand::Trace(args) => run_events_trace(args, shared),
            EventsCommand::Root(args) => run_events_root(args, shared),
            EventsCommand::Descendants(args) => run_events_descendants(args, shared),
            EventsCommand::Requeue(args) => run_events_requeue(args, shared),
        };
    }
    let database = shared.database()?;
    let dispatch = open_dispatch(&database)?;
    let events = dispatch
        .list_events(&EventFilter {
            event_type: args.event_type,
            session_id: args.session,
            after_cursor: args.after,
            limit: Some(args.limit),
            ..EventFilter::default()
        })
        .map_err(session_backend_error)?;
    let mut stdout = io::stdout().lock();
    for event in events {
        write_event_line(&mut stdout, &event, args.json)?;
    }
    Ok(0)
}

fn format_event_line(event: &Event) -> String {
    let mut out = format!(
        "#{}  {}  {}  source={}",
        event.cursor.unwrap_or(0),
        event.id,
        event.event_type,
        event.source
    );
    if let Some(session) = &event.session_id {
        let _ = write!(out, "  session={session}");
    }
    if let Some(parent) = &event.caused_by {
        let _ = write!(out, "  caused_by={parent}");
    }
    out
}

fn write_event_line(
    stdout: &mut impl io::Write,
    event: &Event,
    json: bool,
) -> Result<(), CliError> {
    if json {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string(event).map_err(io_error)?
        )?;
    } else {
        writeln!(stdout, "{}", format_event_line(event))?;
    }
    Ok(())
}

fn run_events_emit(args: EventsEmitArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if args.event_type.trim().is_empty() {
        return Err(usage_error("event type must be non-empty"));
    }
    let raw_payload = if args.payload == "-" {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        buf
    } else {
        args.payload
    };
    let payload: Value = serde_json::from_str(&raw_payload)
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
            write_event_line(&mut stdout, event, args.json)?;
        }
        stdout.flush()?;
    }

    if !args.follow {
        return Ok(0);
    }

    if let Some(socket) = ansi_frontend::served_socket(&database).map_err(session_backend_error)? {
        let mut client =
            ansi_transport::Client::attach(&socket, "").map_err(session_backend_error)?;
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
                let parsed = serde_json::from_str::<Event>(line).ok();
                if let Some(prefix) = prefix
                    && let Some(event) = &parsed
                    && !event.event_type.starts_with(prefix)
                {
                    continue;
                }
                let mut stdout = io::stdout().lock();
                if args.json {
                    writeln!(stdout, "{line}")?;
                } else if let Some(event) = &parsed {
                    writeln!(stdout, "{}", format_event_line(event))?;
                } else {
                    writeln!(stdout, "{line}")?;
                }
                stdout.flush()?;
            }
        }
        let _closed = client.close(fid);
        return Ok(0);
    }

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
                    write_event_line(&mut stdout, event, args.json)?;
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
