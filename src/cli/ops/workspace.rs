//! Workspace operational subcommands: `agents graph`, `blame`, and `doctor`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::path::Path;
use std::process::Command as ProcessCommand;

use ansi_dispatch::{DeliveryStatus, Dispatch, QueueItemStatus};
use ansi_journal::HeadExpectation;
use serde_json::{Value, json};

use crate::cli::args::SharedArgs;
use crate::cli::inspect::open_dispatch;
use crate::cli::{CliError, OutputFormat, io_error, session_backend_error, usage_error};
use crate::host::project_config::ProjectConfig;
use crate::host::{Project, ProjectRevision};

use super::{AgentsArgs, AgentsCommand, AgentsGraphArgs, BlameArgs};

pub(in crate::cli) fn run_agents(args: AgentsArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if let Some(AgentsCommand::Graph(graph)) = args.command {
        return run_agents_graph(graph, shared);
    }
    let format = OutputFormat::from_json_flag(args.json);
    let workspace = shared.workspace()?;
    let project = Project::open(&workspace).map_err(session_backend_error)?;
    let revision = project.revision().map_err(session_backend_error)?;
    let status = revision.status();
    if format == OutputFormat::Json {
        println!("{}", serde_json::to_string(&status).map_err(io_error)?);
        return Ok(0);
    }
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "revision {}", status.revision_id)?;
    for agent in status.agents {
        let schedules = match agent.schedule_count {
            0 => String::new(),
            1 => "  1 schedule".to_owned(),
            count => format!("  {count} schedules"),
        };
        writeln!(stdout, "{}  {}{schedules}", agent.slug, agent.description)?;
    }
    Ok(0)
}

fn run_agents_graph(args: AgentsGraphArgs, shared: SharedArgs) -> Result<u8, CliError> {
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

pub(in crate::cli) fn run_blame(args: BlameArgs, shared: SharedArgs) -> Result<u8, CliError> {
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

pub(in crate::cli) fn run_doctor(shared: SharedArgs, format: OutputFormat) -> Result<u8, CliError> {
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

    let config = doctor_config(&workspace, &mut push);
    doctor_agents(&workspace, &mut push);
    if let Some(config) = &config {
        doctor_adapters(config, &mut push);
    }
    doctor_database(&database, &mut push);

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

fn doctor_config(
    workspace: &Path,
    push: &mut impl FnMut(&str, &str, String),
) -> Option<ProjectConfig> {
    match ProjectConfig::load(workspace) {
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
    }
}

fn doctor_agents(workspace: &Path, push: &mut impl FnMut(&str, &str, String)) {
    if workspace.join("agents").exists() {
        match ProjectRevision::load(workspace) {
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
                doctor_agent_assets(revision.all_agent_assets(), push);
            }
            Err(error) => push("agents", "error", error.to_string()),
        }
    } else {
        push(
            "agents",
            "warn",
            "no agents/ directory in workspace (interactive built-in agent only)".to_owned(),
        );
    }

    match ProjectRevision::load_global_agents() {
        Ok(global) if !global.agents.is_empty() => {
            push(
                "global-agents",
                "ok",
                format!("{} global agent(s) in ~/.ansi/agents", global.agents.len()),
            );
            doctor_agent_assets(&global.assets, push);
        }
        Ok(_) => {}
        Err(error) => push("global-agents", "error", error.to_string()),
    }
}

fn doctor_adapters(config: &ProjectConfig, push: &mut impl FnMut(&str, &str, String)) {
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

fn doctor_database(database: &Path, push: &mut impl FnMut(&str, &str, String)) {
    if !database.exists() {
        push(
            "database",
            "ok",
            format!("no runtime database yet at {}", database.display()),
        );
        return;
    }
    let dispatch = match Dispatch::open_read_only(database) {
        Ok(dispatch) => dispatch,
        Err(error) => {
            push("database", "error", error.to_string());
            return;
        }
    };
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
