//! CLI presentation wrapper for `ansi runtime serve`, `status`, `stop`, `reload`, and `restart`.
//!
//! All lease probing, detached startup, health checks, graceful shutdown, and
//! stale artifact cleanup live in `ansi_frontend::launcher`.

use std::io::{self, Write as _};
use std::os::unix::process::CommandExt;
use std::path::Path;

use super::args::SharedArgs;
use super::{CliError, OutputFormat, block_on, io_error, session_backend_error};
use ansi_frontend::runtime_services::RuntimePaths;
use ansi_frontend::{
    DaemonStatus, ReloadReport, StatusReport, ensure_runtime, probe_runtime, reload_runtime,
    runtime_command, status_report, stop_runtime,
};

pub(super) use ansi_cli::cli::serve::*;
pub(super) fn run_serve(args: ServeArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let mut command = runtime_command()?;
    command
        .arg("serve")
        .arg(shared.workspace()?)
        .arg(shared.database()?);
    if let Some(address) = args.listen {
        command.arg(address.to_string());
    }
    Err(command.exec().into())
}

pub(super) fn run_child_host(workspace: &Path, database: &Path) -> Result<u8, CliError> {
    Err(runtime_command()?
        .arg("__shell-host")
        .arg(workspace)
        .arg(database)
        .exec()
        .into())
}

pub(super) fn run_status(shared: SharedArgs, format: OutputFormat) -> Result<u8, CliError> {
    let paths = runtime_paths(&shared)?;
    let report = block_on(async { Ok(status_report(&paths).await) })?;
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string(&report).map_err(io_error)?),
        OutputFormat::Text => print_status(&report)?,
    }
    Ok(if report.status == DaemonStatus::Running {
        0
    } else {
        1
    })
}

pub(super) fn run_stop(shared: SharedArgs) -> Result<u8, CliError> {
    let paths = runtime_paths(&shared)?;
    block_on(async {
        stop_runtime(&paths).await.map_err(session_backend_error)?;
        println!("Runtime is stopped.");
        Ok(0)
    })
}

pub(super) fn run_reload(shared: SharedArgs, format: OutputFormat) -> Result<u8, CliError> {
    let paths = runtime_paths(&shared)?;
    let expected_workspace = if shared.workspace.is_some() {
        Some(shared.workspace()?)
    } else {
        None
    };
    let report = block_on(async {
        reload_runtime(&paths, expected_workspace.as_deref())
            .await
            .map_err(session_backend_error)
    })?;
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string(&report).map_err(io_error)?),
        OutputFormat::Text => print_reloaded(&report)?,
    }
    Ok(0)
}

pub(super) fn run_restart(shared: SharedArgs) -> Result<u8, CliError> {
    let paths = runtime_paths(&shared)?;
    let report = block_on(async { Ok(probe_runtime(&paths).await) })?;
    match report.status {
        DaemonStatus::Stopped | DaemonStatus::Stale => {
            println!("Runtime is stopped; no restart needed.");
            return Ok(0);
        }
        DaemonStatus::Degraded => {
            return Err(session_backend_error(
                report
                    .detail
                    .unwrap_or_else(|| "the runtime is degraded".to_owned()),
            ));
        }
        DaemonStatus::Running | DaemonStatus::Stopping => {}
    }
    let workspace = report
        .project_root
        .ok_or_else(|| session_backend_error("runtime metadata has no workspace".to_owned()))?;
    block_on(async {
        stop_runtime(&paths).await.map_err(session_backend_error)?;
        println!("Runtime is stopped.");
        Ok(())
    })?;
    ensure_runtime(&workspace, paths.dispatch()).map_err(session_backend_error)?;
    println!(
        "Runtime restarted with {}.",
        std::env::current_exe()?.display()
    );
    Ok(0)
}

fn runtime_paths(shared: &SharedArgs) -> Result<RuntimePaths, CliError> {
    Ok(RuntimePaths::for_database(shared.database()?)?)
}

fn print_reloaded(report: &ReloadReport) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Runtime reloaded.")?;
    if let Some(project_root) = &report.project_root {
        writeln!(stdout, "Workspace: {}", project_root.display())?;
    }
    writeln!(stdout, "Revision: {}", report.project.revision_id)?;
    for agent in &report.project.agents {
        writeln!(stdout, "  {}  {}", agent.slug, agent.description)?;
    }
    if !report.serving_background {
        writeln!(
            stdout,
            "Note: runtime is in interactive-only mode; run `ansi runtime serve` to activate schedules and event routing."
        )?;
    }
    Ok(())
}

fn print_status(report: &StatusReport) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Runtime: {}", report.status.name())?;
    if let Some(version) = &report.ansi_version {
        writeln!(stdout, "Version: {version}")?;
    }
    if let Some(pid) = report.pid {
        writeln!(stdout, "PID: {pid}")?;
    }
    if let Some(project_root) = &report.project_root {
        writeln!(stdout, "Workspace: {}", project_root.display())?;
    }
    if let Some(socket) = &report.socket {
        writeln!(stdout, "Socket: {}", socket.display())?;
    }
    if let Some(project) = &report.project {
        writeln!(stdout, "Revision: {}", project.revision_id)?;
        for agent in &project.agents {
            writeln!(stdout, "  {}  {}", agent.slug, agent.description)?;
        }
    }
    if let Some(runtime) = &report.runtime {
        writeln!(
            stdout,
            "Agents running: {} of {}",
            runtime.active_agents, runtime.agent_capacity
        )?;
        for (status, count) in &runtime.queue {
            writeln!(stdout, "  queue {status}: {count}")?;
        }
    }
    if let Some(detail) = &report.detail {
        writeln!(stdout, "Detail: {detail}")?;
    }
    if let Some(health) = &report.health
        && let Some(delay) = health.retry_delay_ms
    {
        writeln!(stdout, "Retry delay: {delay} ms")?;
    }
    if report.status == DaemonStatus::Stopped {
        writeln!(stdout, "Next: ansi runtime serve")?;
    }
    Ok(())
}
