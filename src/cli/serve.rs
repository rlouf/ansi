//! CLI presentation wrapper for `ansi runtime serve`, `status`, `stop`, and `restart`.
//!
//! All lease probing, detached startup, health checks, graceful shutdown, and
//! stale artifact cleanup live in `ansi_host::server::lifecycle`.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use clap::Args;

use crate::host::runtime_services::{RuntimeOwnerMode, RuntimePaths};
use crate::host::{
    ApplicationState, DaemonStatus, OwnedRuntime, OwnedRuntimeStart, OwnershipError, ProjectConfig,
    RootClient, StatusReport, check_project_models, ensure_runtime, probe_runtime, status_report,
    stop_runtime, wait_for_shutdown,
};

use super::args::SharedArgs;
use super::{CliError, OutputFormat, block_on, io_error, session_backend_error};

/// Options for serving a workspace.
#[derive(Debug, Args)]
pub(super) struct ServeArgs {
    /// Override [ninep].bind for this runtime (no authentication or TLS).
    #[arg(long, value_name = "ADDRESS:PORT")]
    listen: Option<std::net::SocketAddr>,
}

pub(super) fn run_serve(args: ServeArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let workspace = shared.workspace()?;
    let paths = runtime_paths(&shared)?;
    block_on(serve(
        workspace,
        paths,
        RuntimeOwnerMode::Foreground,
        args.listen,
    ))
}

pub(super) fn run_child_host(workspace: &Path, database: &Path) -> Result<u8, CliError> {
    nix::unistd::setsid().map_err(io::Error::from)?;
    let workspace = fs::canonicalize(workspace)?;
    let paths = RuntimePaths::for_database(database)?;
    block_on(serve(workspace, paths, RuntimeOwnerMode::Detached, None))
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

fn print_status(report: &StatusReport) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Runtime: {}", report.status.name())?;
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

/// Owns the runtime for one state directory until a signal or `ansi runtime stop`.
async fn serve(
    workspace: PathBuf,
    paths: RuntimePaths,
    mode: RuntimeOwnerMode,
    listen: Option<std::net::SocketAddr>,
) -> Result<u8, CliError> {
    let configured = ProjectConfig::load(&workspace).map_err(session_backend_error)?;
    let address = listen.or(configured.ninep_bind);
    let instance_id = uuid::Uuid::new_v4().to_string();
    let max_attempts = if mode == RuntimeOwnerMode::Detached {
        10
    } else {
        1
    };
    let mut owned = None;
    for attempt in 0..max_attempts {
        let start = match mode {
            RuntimeOwnerMode::Foreground => OwnedRuntimeStart::Foreground,
            RuntimeOwnerMode::Detached => OwnedRuntimeStart::Detached,
        };
        match OwnedRuntime::bind(&workspace, paths.clone(), start, &instance_id).await {
            Ok(bound) => {
                owned = Some(bound);
                break;
            }
            Err(OwnershipError::LeaseHeld) if attempt + 1 < max_attempts => {
                // Retry briefly in detached mode so a transient shared-lock
                // probe from the parent's `lease_is_held` does not cause this
                // freshly spawned daemon to yield prematurely.
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(OwnershipError::LeaseHeld) if listen.is_some() => {
                return Err(session_backend_error(
                    "stop the existing runtime before overriding its 9P listener with --listen",
                ));
            }
            Err(OwnershipError::LeaseHeld) => return join_running_runtime(&paths, mode).await,
            Err(error) => return Err(session_backend_error(error)),
        }
    }
    let Some(owned) = owned else {
        return join_running_runtime(&paths, mode).await;
    };
    // Bind only after acquiring ownership, so another process cannot claim
    // this port while probing or joining an existing runtime.
    let remote = match address {
        Some(address) => {
            if !address.ip().is_loopback() {
                eprintln!(
                    "warning: unauthenticated 9P grants full runtime access; use only on a trusted network"
                );
            }
            match tokio::net::TcpListener::bind(address).await {
                Ok(listener) => Some(listener),
                Err(error) => {
                    let _ = owned.stop().await;
                    return Err(io_error(format!(
                        "cannot bind 9P listener at {address}: {error}"
                    )));
                }
            }
        }
        None => None,
    };
    let mut host_shutdown = owned.server().host_shutdown();
    if mode == RuntimeOwnerMode::Foreground {
        warn_about_models(owned.state()).await?;
    }
    println!(
        "Runtime is running.\nPID: {}\nPress Ctrl-C to stop.",
        std::process::id()
    );
    io::stdout().flush()?;
    let wait = if let Some(listener) = remote {
        eprintln!("9P listening on {}", listener.local_addr()?);
        tokio::select! {
            result = wait_for_shutdown(owned.server(), &mut host_shutdown) => {
                result.map_err(session_backend_error)
            }
            result = serve_remote(listener, paths.socket()) => result.map_err(io_error),
        }
    } else {
        wait_for_shutdown(owned.server(), &mut host_shutdown)
            .await
            .map_err(session_backend_error)
    };
    let stopped = owned.stop().await;
    wait?;
    stopped.map_err(session_backend_error)?;
    println!("Runtime stopped.");
    Ok(0)
}

/// A transport only: every TCP connection gets its own trusted Unix socket
/// connection. Dropping this future closes the listener and all relays, but
/// does not cancel any admitted work.
async fn serve_remote(listener: tokio::net::TcpListener, socket: &Path) -> io::Result<()> {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if connections.len() < 128 => {
                let (mut client, _) = accepted?;
                let socket = socket.to_path_buf();
                connections.spawn(async move {
                    let mut runtime = tokio::net::UnixStream::connect(socket).await?;
                    tokio::io::copy_bidirectional(&mut client, &mut runtime).await?;
                    Ok::<(), io::Error>(())
                });
            }
            finished = connections.join_next(), if !connections.is_empty() => {
                if let Some(Ok(Err(error))) = finished
                    && error.kind() != io::ErrorKind::ConnectionReset
                    && error.kind() != io::ErrorKind::BrokenPipe
                {
                    eprintln!("warning: 9P relay: {error}");
                }
            }
        }
    }
}

/// What `ansi runtime serve` does when another process already holds the lease:
/// a detached start quietly yields, a foreground one asks the running
/// runtime to serve this workspace's agents.
async fn join_running_runtime(
    paths: &RuntimePaths,
    mode: RuntimeOwnerMode,
) -> Result<u8, CliError> {
    if mode == RuntimeOwnerMode::Detached {
        return Ok(0);
    }
    let report = probe_runtime(paths).await;
    match report.pid {
        Some(pid) if report.status == DaemonStatus::Running => {
            RootClient::attach(paths.socket())
                .map_err(session_backend_error)?
                .call("ctl", &serde_json::json!({"op": "serve"}))
                .map_err(session_backend_error)?;
            println!("Runtime is already running.\nPID: {pid}");
            Ok(0)
        }
        _other => Err(session_backend_error(report.detail.unwrap_or_else(|| {
            format!("the runtime is {}", report.status.name())
        }))),
    }
}

async fn warn_about_models(state: &ApplicationState) -> Result<(), CliError> {
    let revision = state.revision().map_err(session_backend_error)?;
    match check_project_models(&revision).await {
        Ok(warnings) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
        }
        Err(error) => eprintln!("warning: {error}"),
    }
    Ok(())
}
