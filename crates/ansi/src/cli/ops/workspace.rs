//! Workspace operational subcommands: `agents graph` and `doctor`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::path::Path;

use ansi_dispatch::{Dispatch, QueueItemStatus};
use ansi_journal::HeadExpectation;
use serde_json::{Value, json};

use crate::cli::args::SharedArgs;
use crate::cli::{CliError, OutputFormat, io_error, session_backend_error};
use ansi_frontend::project_config::ProjectConfig;
use ansi_frontend::{Project, ProjectRevision};

use super::{AgentsArgs, AgentsCommand, AgentsGraphArgs};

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

    let mut events = BTreeSet::new();
    let mut edges: Vec<(String, String, &'static str)> = Vec::new();
    let mut agent_nodes = Vec::new();
    for agent in revision.agents().filter(|agent| agent.enabled) {
        agent_nodes.push(agent.slug.clone());
        for sub in &agent.subscribes {
            events.insert(sub.event.clone());
            edges.push((
                format!("event:{}", sub.event),
                format!("agent:{}", agent.slug),
                "subscribes",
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

    if args.json {
        let edge_docs: Vec<Value> = edges
            .iter()
            .map(|(from, to, kind)| json!({"from": from, "to": to, "kind": kind}))
            .collect();
        let doc = json!({
            "revision_id": revision.revision_id(),
            "agents": agent_nodes,
            "events": events,
            "edges": edge_docs,
        });
        println!("{}", serde_json::to_string(&doc).map_err(io_error)?);
        return Ok(0);
    }

    let mut stdout = io::stdout().lock();
    if args.dot {
        writeln!(stdout, "digraph ansi {{")?;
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

    doctor_config(&workspace, &mut push);
    doctor_model(&workspace, &mut push);
    doctor_vm(&workspace, &mut push);
    doctor_agents(&workspace, &mut push);
    doctor_plugins(&workspace, &mut push);
    doctor_skills(&workspace, &mut push);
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
        let styled = crate::ui::OutputStyle::detect(&io::stdout()) == crate::ui::OutputStyle::Ansi;
        let mut stdout = io::stdout().lock();
        for check in &checks {
            let status = check["status"].as_str().unwrap_or("?");
            let badge = format_doctor_status(status, styled);
            writeln!(
                stdout,
                "{badge} {}: {}",
                check["name"].as_str().unwrap_or("?"),
                check["detail"].as_str().unwrap_or_default()
            )?;
        }
    }
    Ok(u8::from(has_error))
}

fn format_doctor_status(status: &str, styled: bool) -> String {
    if !styled {
        return format!("[{status}]");
    }
    let code = match status {
        "ok" => Some("\x1b[32m"),
        "warn" => Some("\x1b[33m"),
        "error" => Some("\x1b[31m"),
        _ => None,
    };
    match code {
        Some(escape) => format!("{escape}[{status}]\x1b[0m"),
        None => format!("[{status}]"),
    }
}

fn doctor_config(workspace: &Path, push: &mut impl FnMut(&str, &str, String)) {
    match ProjectConfig::load(workspace) {
        Ok(config) => {
            push(
                "config",
                "ok",
                format!(
                    "ansi.toml valid (http={})",
                    config
                        .http
                        .as_ref()
                        .map(|http| http.bind.as_str())
                        .unwrap_or("off")
                ),
            );
        }
        Err(error) => {
            push("config", "error", error);
        }
    }
}

fn doctor_model(workspace: &Path, push: &mut impl FnMut(&str, &str, String)) {
    match ansi_frontend::model::resolve(None, workspace, "ansi-doctor") {
        Ok(resolved) => {
            push(
                "model",
                "ok",
                format!(
                    "{} ({}, {})",
                    resolved.selection.name,
                    resolved.selection.api,
                    resolved.source_label()
                ),
            );
        }
        Err(error) => {
            let status = if error.starts_with("no default model profile is configured") {
                "warn"
            } else {
                "error"
            };
            push("model", status, error);
        }
    }
}

fn doctor_vm(workspace: &Path, push: &mut impl FnMut(&str, &str, String)) {
    let vm_cfg = ProjectConfig::load(workspace).ok().and_then(|cfg| cfg.vm);
    let oci_image = std::env::var("ANSI_VM_IMAGE")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| vm_cfg.as_ref().and_then(|vm| vm.image.clone()))
        .or_else(|| {
            vm_cfg
                .as_ref()
                .filter(|vm| vm.uses_oci())
                .map(|_| ansi_frontend::project_config::DEFAULT_OCI_IMAGE.to_owned())
        });
    let oci_suffix = match &oci_image {
        Some(image) => {
            let mut extras = Vec::new();
            if let Some(vm) = &vm_cfg {
                if !vm.packages.is_empty() {
                    extras.push(format!("{} package(s)", vm.packages.len()));
                }
                if vm.setup.is_some() {
                    extras.push("custom setup".to_owned());
                }
            }
            if extras.is_empty() {
                format!("; OCI preset={image}")
            } else {
                format!("; OCI preset={image} ({})", extras.join(", "))
            }
        }
        None => String::new(),
    };
    if let Some(controller) =
        std::env::var_os("ANSI_SHELL_CONTROLLER").filter(|value| !value.is_empty())
    {
        push(
            "vm",
            "ok",
            format!(
                "using ANSI_SHELL_CONTROLLER={}{oci_suffix}",
                Path::new(&controller).display()
            ),
        );
        return;
    }
    match crate::cli::vm::cache_dir() {
        Ok(cache) => {
            let bundle = cache.join("microvm-v5");
            if bundle.join("vmlinuz").is_file() && bundle.join("initramfs.cpio.gz").is_file() {
                push(
                    "vm",
                    "ok",
                    format!(
                        "micro-VM kernel+initrd ready at {}{oci_suffix}",
                        bundle.display()
                    ),
                );
            } else {
                push(
                    "vm",
                    "warn",
                    format!(
                        "micro-VM boot bundle not downloaded yet in {}; will download (~15 MB) on first run{oci_suffix}",
                        bundle.display()
                    ),
                );
            }
        }
        Err(error) => push("vm", "warn", error.to_string()),
    }
}

fn doctor_agents(workspace: &Path, push: &mut impl FnMut(&str, &str, String)) {
    if ProjectRevision::declares_agents(workspace) {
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
            "no agents declared in agents/ (interactive built-in agent only)".to_owned(),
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

fn doctor_plugins(workspace: &Path, push: &mut impl FnMut(&str, &str, String)) {
    for (name, status, detail) in crate::cli::plugins::offline_plugin_checks(workspace) {
        push(&name, status, detail);
    }
}

fn doctor_skills(workspace: &Path, push: &mut impl FnMut(&str, &str, String)) {
    let catalog = ansi_frontend::discover_skills(workspace);
    if catalog.diagnostics.is_empty() {
        push(
            "skills",
            "ok",
            format!("{} usable skill(s)", catalog.skills.len()),
        );
    } else {
        push(
            "skills",
            "warn",
            format!(
                "{} usable skill(s), {} diagnostic(s): {}",
                catalog.skills.len(),
                catalog.diagnostics.len(),
                catalog.diagnostics.join("; ")
            ),
        );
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
    assets_by_slug: &BTreeMap<String, ansi_frontend::project_revision::AgentAssets>,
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
            if !ansi_frontend::project_revision::assets::hook_has_valid_header(&asset.path) {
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
