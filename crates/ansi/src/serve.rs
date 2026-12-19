//! Acquires the runtime lease before binding any public listener.
use super::CliError;
use super::{io_error, session_backend_error};
use ansi_host::runtime_services::{
    DEFAULT_TRIAL_PERIOD, ReleaseList, ReleaseStore, RuntimeOwnerMode, RuntimePaths, Trial,
    make_permanent, record_start,
};
use ansi_host::{
    ApplicationState, DaemonStatus, OwnedRuntime, OwnedRuntimeStart, OwnershipError, ProjectConfig,
    RootClient, check_project_models, probe_runtime, wait_for_shutdown,
};
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How long a release that is not healthy at the end of its trial waits
/// before it is looked at again.
const TRIAL_RECHECK: Duration = Duration::from_secs(30);

/// Owns the runtime for one state directory until a signal or `ansi runtime stop`.
pub(super) async fn serve(
    workspace: PathBuf,
    paths: RuntimePaths,
    mode: RuntimeOwnerMode,
    listen: Option<std::net::SocketAddr>,
) -> Result<u8, CliError> {
    let configured = ProjectConfig::load(&workspace).map_err(session_backend_error)?;
    let address = listen.or(configured.ninep_bind);
    let instance_id = uuid::Uuid::new_v4().to_string();
    let trial_period = configured.trial_period.unwrap_or(DEFAULT_TRIAL_PERIOD);
    let mut recorded = None;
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
        let bound =
            OwnedRuntime::bind_with(&workspace, paths.clone(), start, &instance_id, |paths| {
                recorded = record_release(paths, trial_period);
            });
        match bound.await {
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
            match owned.server().serve_tcp(address) {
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
    // A release that is not yet permanent proves itself while it serves.
    let trial = recorded.and_then(|list| list.trial).map(|trial| {
        tokio::spawn(prove_release(
            Arc::clone(owned.state()),
            paths.clone(),
            trial,
        ))
    });
    let wait = if let Some(mut listener) = remote {
        eprintln!("9P listening on {}", listener.local_addr());
        tokio::select! {
            result = wait_for_shutdown(owned.server(), &mut host_shutdown) => {
                result.map_err(session_backend_error)
            }
            result = listener.wait() => result.map_err(io_error),
        }
    } else {
        wait_for_shutdown(owned.server(), &mut host_shutdown)
            .await
            .map_err(session_backend_error)
    };
    if let Some(trial) = &trial {
        trial.abort();
    }
    let stopped = owned.stop().await;
    wait?;
    stopped.map_err(session_backend_error)?;
    println!("Runtime stopped.");
    Ok(0)
}

/// Records the release of this process in the release list of the store and
/// keeps its executables, so that the release can start again after an
/// installer has replaced it. The runtime serves the store also when this
/// fails: the kept release is a way back, not a condition to run.
fn record_release(paths: &RuntimePaths, trial_period: Duration) -> Option<ReleaseList> {
    let recorded = ReleaseStore::for_user()
        .map_err(|error| error.to_string())
        .and_then(|store| {
            record_start(
                paths,
                &store,
                &ansi_dispatch::Release::current(),
                ansi_frontend::vm_launch_config().as_ref(),
                trial_period,
                now_ms(),
            )
            .map_err(|error| error.to_string())
        });
    match recorded {
        Ok(list) => {
            let own = list.on_trial().or(list.permanent());
            if let Some(cause) = own.and_then(|record| record.keep_error.as_ref()) {
                eprintln!("warning: the executables of this release are not kept: {cause}");
            }
            Some(list)
        }
        Err(error) => {
            eprintln!("warning: cannot record this release: {error}");
            None
        }
    }
}

/// Makes the release of this process permanent when it is healthy at the end
/// of its trial. A release that is not healthy then stays on trial and is
/// looked at again.
async fn prove_release(state: Arc<ApplicationState>, paths: RuntimePaths, trial: Trial) {
    let remaining = u64::try_from(trial.until_ms.saturating_sub(now_ms())).unwrap_or(0);
    println!(
        "This release is on trial for {} s. It becomes permanent if it stays healthy.",
        remaining.div_ceil(1000)
    );
    if let Err(cause) = state.self_check() {
        eprintln!("warning: the self-check of the release on trial failed: {cause}");
    }
    let mut wait = Duration::from_millis(remaining);
    loop {
        tokio::time::sleep(wait).await;
        match state.self_check() {
            Ok(()) => break,
            Err(cause) => {
                eprintln!("warning: the release on trial is not healthy: {cause}");
                wait = TRIAL_RECHECK;
            }
        }
    }
    let made = ReleaseStore::for_user()
        .map_err(|error| error.to_string())
        .and_then(|store| {
            make_permanent(&paths, &store, &trial.digest).map_err(|error| error.to_string())
        });
    match made {
        Ok(true) => println!("This release is permanent."),
        Ok(false) => {}
        Err(error) => eprintln!("warning: cannot make this release permanent: {error}"),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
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
