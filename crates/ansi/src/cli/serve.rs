//! CLI presentation wrapper for `ansi runtime serve`, `status`, `stop`, `reload`, and `restart`.
//!
//! All lease probing, detached startup, health checks, graceful shutdown, and
//! stale artifact cleanup live in `ansi_frontend::launcher`.

use std::io::{self, Write as _};
use std::os::unix::process::CommandExt;
use std::path::Path;

use super::args::SharedArgs;
use super::{CliError, OutputFormat, block_on, io_error, session_backend_error, usage_error};
use ansi_frontend::ProjectConfig;
use ansi_frontend::runtime_services::{
    DEFAULT_TRIAL_PERIOD, GoBack, GoBackError, ReleaseList, ReleaseRecord, ReleaseStore,
    RuntimePaths, Snapshot, TRIAL_FAILURE_WINDOW, journal_cannot_be_saved, kept_release,
    record_store_set_aside, release_digest_at, select_release,
};
use ansi_frontend::{
    DaemonStatus, DrainOutcome, ReloadReport, StatusReport, drain_runtime, ensure_runtime,
    probe_runtime, reload_runtime, runtime_command, status_report, stop_runtime,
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

/// Refuses a restart that a session asks for. A session runs on the runtime,
/// so it cannot be the one that replaces it. The markers are those of a
/// session's shell. The boundary itself is the VM: a session's shell has no
/// ansi executable and no store, and its attachment has no `ctl` file.
fn refuse_inside_a_session() -> Result<(), CliError> {
    let inside = ["ANSI_SESSION", ansi_frontend::TOKEN_VARIABLE]
        .into_iter()
        .any(|variable| std::env::var_os(variable).is_some_and(|value| !value.is_empty()));
    if inside {
        return Err(session_backend_error(
            "a session cannot restart the runtime that runs it; run this command from a terminal outside a session",
        ));
    }
    Ok(())
}

/// Restarts with another executable. The client of that executable does the
/// restart, so that the candidate uses its own checks, its own VM files and
/// its own rules for a trial. This client first asks it for its check, and
/// stops there when the candidate cannot open the store.
pub(super) fn run_restart_with(shared: SharedArgs, args: &RestartArgs) -> Result<u8, CliError> {
    let with = args
        .with
        .as_deref()
        .ok_or_else(|| usage_error("pass --with PATH"))?;
    let runtime = if with.is_dir() {
        with.join(ansi_frontend::runtime_services::RUNTIME_EXECUTABLE)
    } else {
        with.to_path_buf()
    };
    let runtime = std::fs::canonicalize(&runtime)
        .map_err(|error| usage_error(format!("cannot use {}: {error}", runtime.display())))?;
    let is_runtime = runtime.is_file()
        && runtime.file_name()
            == Some(std::ffi::OsStr::new(
                ansi_frontend::runtime_services::RUNTIME_EXECUTABLE,
            ));
    if !is_runtime {
        return Err(usage_error(format!(
            "{} is not an ansi-runtime executable; give a directory that contains ansi-runtime, or its path",
            runtime.display()
        )));
    }
    let database = shared.database()?;
    let candidate = |flags: &[&str]| {
        let mut command = std::process::Command::new(&runtime);
        command
            .args(["local-cli", "ansi", "--session-store"])
            .arg(&database);
        if let Some(workspace) = &shared.workspace {
            command.arg("-C").arg(workspace);
        }
        command.args(["runtime", "restart"]).args(flags);
        command
    };
    if args.check {
        let flags: &[&str] = if args.json {
            &["--check", "--json"]
        } else {
            &["--check"]
        };
        return Err(candidate(flags).exec().into());
    }
    refuse_inside_a_session()?;
    let check = candidate(&["--check", "--json"]).output()?;
    let Ok(report) = serde_json::from_slice::<serde_json::Value>(&check.stdout) else {
        let said = String::from_utf8_lossy(&check.stderr);
        return Err(session_backend_error(format!(
            "the executable at {} cannot check a restart ({}): {}\nThe runtime continues.",
            runtime.display(),
            check.status,
            said.lines().next().unwrap_or("it printed no report")
        )));
    };
    let version = report["executable"]["ansi_version"]
        .as_str()
        .unwrap_or("unknown");
    if let Some(refusal) = report["effect"]["refusal"].as_str() {
        return Err(session_backend_error(format!(
            "the executable at {} (version {version}) cannot open the store: {refusal}\nThe runtime continues.",
            runtime.display()
        )));
    }
    println!("Restarting with {} (version {version}).", runtime.display());
    io::stdout().flush()?;
    let wait = format!("{}s", args.within.as_secs());
    let flags: &[&str] = if args.now {
        &["--now"]
    } else {
        &["--within", &wait]
    };
    Err(candidate(flags).exec().into())
}

pub(super) fn run_restart(shared: SharedArgs, args: &RestartArgs) -> Result<u8, CliError> {
    refuse_inside_a_session()?;
    let paths = runtime_paths(&shared)?;
    let report = block_on(async { Ok(probe_runtime(&paths).await) })?;
    match report.status {
        DaemonStatus::Stopped | DaemonStatus::Stale => {
            println!("Runtime is stopped; no restart needed.");
            // The store decides which release serves it, and a restart is
            // how a person changes that. It is the same with no runtime.
            if select_own_release(&paths)? {
                println!("The next start uses this executable.");
            }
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
    // A release that raises the journal level saves the journal when it
    // starts. Find a journal that cannot be saved now, while the runtime
    // that runs can continue.
    if let Some(cause) = journal_cannot_be_saved(&paths, &ansi_dispatch::Release::current()) {
        return Err(session_backend_error(format!(
            "this executable raises the journal level of the store, and the journal cannot be saved first: {cause}\nThe runtime continues."
        )));
    }
    wait_for_a_turn_boundary(&paths, args)?;
    // A person who restarts the runtime with a release asks for that
    // release. The store takes it as its serving release: every start uses
    // it from now on, and a failure of an earlier trial does not keep it
    // out.
    let own = own_release_digest();
    select_own_release(&paths)?;
    stop(&paths)?;
    ensure_runtime(&workspace, paths.dispatch()).map_err(session_backend_error)?;
    let list = ReleaseList::read(&paths).ok().flatten();
    // The release of this executable serves the store when it is the
    // permanent release, or the release on trial with a runtime that runs.
    let serves = |list: &ReleaseList, own: &String| {
        list.permanent.as_ref() == Some(own)
            || list
                .trial
                .as_ref()
                .is_some_and(|trial| trial.digest == *own && trial.serving_since_ms.is_some())
    };
    if let (Some(own), Some(list)) = (&own, &list)
        && !serves(list, own)
        && let Some(permanent) = list.permanent()
    {
        println!(
            "This executable does not serve the store. The permanent release {} ({}) serves it.",
            permanent.ansi_version,
            permanent.short_digest()
        );
        let failed = list.failed.as_ref().filter(|failed| failed.digest == *own);
        let last = list
            .failures
            .iter()
            .rev()
            .find(|failure| failure.digest == *own);
        if let Some(cause) = failed
            .map(|failed| &failed.cause)
            .or(last.map(|last| &last.cause))
        {
            println!("Cause: {cause}");
        }
        return Ok(1);
    }
    println!(
        "Runtime restarted with {}.",
        std::env::current_exe()?.display()
    );
    if let Some(list) = &list {
        print_trial(list);
    }
    Ok(0)
}

/// Makes the release of this executable the serving release of the store.
/// Returns whether the store changed its serving release.
fn select_own_release(paths: &RuntimePaths) -> Result<bool, CliError> {
    let (Some(own), Ok(store)) = (own_release_digest(), ReleaseStore::for_user()) else {
        return Ok(false);
    };
    select_release(paths, &store, &own).map_err(session_backend_error)
}

/// Lets the turns that run reach a turn boundary, unless the person asked
/// for a restart now. The runtime holds new turns back meanwhile, so the
/// wait cannot grow.
fn wait_for_a_turn_boundary(paths: &RuntimePaths, args: &RestartArgs) -> Result<(), CliError> {
    if args.now {
        return Ok(());
    }
    // The count is only for the message. A runtime whose status this
    // executable cannot read still restarts, as an upgrade needs.
    let running = block_on(async { Ok(status_report(paths).await) })?
        .runtime
        .map_or(0, |runtime| runtime.active_agents);
    if running > 0 {
        println!(
            "Waiting for {running} running {} to reach a turn boundary (limit {}).",
            plural(running),
            wait_text(args.within)
        );
    }
    let outcome = block_on(async {
        drain_runtime(paths, args.within)
            .await
            .map_err(session_backend_error)
    })?;
    match outcome {
        DrainOutcome::Drained => {}
        DrainOutcome::TimedOut { turns_running } => println!(
            "The limit passed. Interrupting {turns_running} {} that still {}.",
            plural(turns_running),
            if turns_running == 1 { "runs" } else { "run" }
        ),
        DrainOutcome::Unsupported => println!(
            "The runtime that runs cannot wait for a turn boundary. Interrupting its turns."
        ),
    }
    Ok(())
}

fn stop(paths: &RuntimePaths) -> Result<(), CliError> {
    block_on(async {
        stop_runtime(paths).await.map_err(session_backend_error)?;
        println!("Runtime is stopped.");
        Ok(())
    })
}

/// Says that the release that started is on trial, when it is.
fn print_trial(list: &ReleaseList) {
    if let (Some(trial), Some(record)) = (&list.trial, list.on_trial()) {
        // The period counts from the start of the runtime that serves.
        let start = trial.serving_since_ms.unwrap_or_else(ansi_frontend::now_ms);
        let period = trial.until_ms.saturating_sub(start);
        println!(
            "Release {} ({}) is on trial. It becomes permanent in {} if it stays healthy.",
            record.ansi_version,
            record.short_digest(),
            span_text(period)
        );
    }
}

/// Goes back to the release before the one that serves the store, from its
/// kept executables. The steps are those of a restart: check, wait for a
/// turn boundary, stop, start, trial. The same command goes forward again.
///
/// The release becomes the serving release of the store, so that a client of
/// another release starts that release too. When the release cannot read the store because
/// the journal level went up, the command shows the snapshot and what a
/// return to it loses, and does nothing more without `--from-snapshot`.
pub(super) fn run_restart_previous(shared: SharedArgs, args: &RestartArgs) -> Result<u8, CliError> {
    let paths = runtime_paths(&shared)?;
    let store = ReleaseStore::for_user()?;
    let list = ReleaseList::read(&paths)
        .map_err(session_backend_error)?
        .unwrap_or_default();
    let Some(target) = list.before_current().cloned() else {
        return Err(session_backend_error(
            "the store has no release before the one that serves it; there is no release to go back to",
        ));
    };
    let kept = kept_release(&paths, &store, &list, &target.digest);
    let report = block_on(async { Ok(status_report(&paths).await) })?;
    if args.check {
        return print_previous_check(&paths, &report, &target, &kept, args.json);
    }
    refuse_inside_a_session()?;
    let running = matches!(
        report.status,
        DaemonStatus::Running | DaemonStatus::Stopping | DaemonStatus::Degraded
    );
    let workspace = report.project_root.clone();
    let name = format!("{} ({})", target.ansi_version, target.short_digest());
    match kept {
        Ok(_checked) if args.from_snapshot => Err(usage_error(format!(
            "release {name} can read the store as it is; --from-snapshot is not necessary and loses journal entries"
        ))),
        Ok(checked) => {
            if running {
                wait_for_a_turn_boundary(&paths, args)?;
            }
            select_release(&paths, &store, &target.digest).map_err(session_backend_error)?;
            if !running {
                println!("Runtime is stopped. The next start uses release {name}.");
                return Ok(0);
            }
            stop(&paths)?;
            start_selected(&paths, workspace.as_deref(), &name, &checked.runtime)
        }
        Err(GoBackError::JournalLevel { snapshot, .. }) if args.from_snapshot => {
            let Some(snapshot) = snapshot else {
                return Err(session_backend_error(format!(
                    "the store has no snapshot that release {name} can read"
                )));
            };
            let runtime = store
                .verified_runtime(&target)
                .map_err(session_backend_error)?;
            snapshot.verify().map_err(session_backend_error)?;
            if running {
                wait_for_a_turn_boundary(&paths, args)?;
                stop(&paths)?;
            }
            let moved = start_from_snapshot(&paths, &store, &target, &runtime, &snapshot)?;
            println!(
                "The store as it was is at {}. ansi does not remove it.",
                moved.display()
            );
            if !running {
                println!("Runtime is stopped. The next start uses release {name} on the snapshot.");
                return Ok(0);
            }
            start_selected(&paths, workspace.as_deref(), &name, &runtime)
        }
        Err(refusal @ GoBackError::JournalLevel { .. }) => {
            print_what_a_return_loses(&paths, &name, &refusal)?;
            Ok(1)
        }
        Err(refusal) => Err(session_backend_error(format!(
            "release {name} cannot serve the store: {refusal}"
        ))),
    }
}

/// Starts the runtime of a store after a person selected its serving
/// release. The launcher starts that release from its kept executables.
fn start_selected(
    paths: &RuntimePaths,
    workspace: Option<&Path>,
    name: &str,
    runtime: &Path,
) -> Result<u8, CliError> {
    let workspace = workspace
        .ok_or_else(|| session_backend_error("runtime metadata has no workspace".to_owned()))?;
    ensure_runtime(workspace, paths.dispatch()).map_err(session_backend_error)?;
    println!(
        "Runtime restarted with release {name} from {}.",
        runtime.display()
    );
    if let Ok(Some(list)) = ReleaseList::read(paths) {
        print_trial(&list);
    }
    Ok(0)
}

/// Moves the store to one side, imports the snapshot into a new store with
/// the runtime of the release, and makes the release the serving release. When the import fails,
/// the store goes back to its place. Returns where the store was moved to.
fn start_from_snapshot(
    paths: &RuntimePaths,
    store: &ReleaseStore,
    target: &ReleaseRecord,
    runtime: &Path,
    snapshot: &Snapshot,
) -> Result<std::path::PathBuf, CliError> {
    let database = paths.dispatch();
    let mut moved = database.as_os_str().to_owned();
    moved.push(format!(".before-snapshot-{}", ansi_frontend::now_ms()));
    let moved = std::path::PathBuf::from(moved);
    // SQLite keeps recent writes in files beside the store.
    let beside = |path: &Path, suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        std::path::PathBuf::from(name)
    };
    let files = [
        (database.to_path_buf(), moved.clone()),
        (beside(database, "-wal"), beside(&moved, "-wal")),
        (beside(database, "-shm"), beside(&moved, "-shm")),
    ];
    for (from, to) in &files {
        if from.exists() {
            std::fs::rename(from, to)?;
        }
    }
    let imported = std::process::Command::new(runtime)
        .arg("import")
        .arg(database)
        .arg(&snapshot.path)
        .output();
    let failure = match imported {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
        Err(error) => Some(error.to_string()),
    };
    if let Some(failure) = failure {
        // Put the store back, over what the failed import left.
        for (from, to) in &files {
            let _removed = std::fs::remove_file(from);
            if to.exists() {
                std::fs::rename(to, from)?;
            }
        }
        return Err(session_backend_error(format!(
            "release {} cannot import the snapshot: {failure}\nThe store is in its place again.",
            target.ansi_version
        )));
    }
    record_store_set_aside(paths, store, &moved).map_err(session_backend_error)?;
    select_release(paths, store, &target.digest).map_err(session_backend_error)?;
    println!(
        "Release {} imported {} journal entries from {}.",
        target.ansi_version,
        snapshot.cursor,
        snapshot.path.display()
    );
    Ok(moved)
}

/// Shows why a release cannot read the store, the snapshot it can read, and
/// the journal entries a return to the snapshot loses.
fn print_what_a_return_loses(
    paths: &RuntimePaths,
    name: &str,
    refusal: &GoBackError,
) -> Result<(), CliError> {
    let GoBackError::JournalLevel {
        store,
        release,
        snapshot,
        ..
    } = refusal
    else {
        return Ok(());
    };
    println!(
        "Release {name} cannot read the store: the store is at journal level {store}, and the release reads up to level {release}."
    );
    let Some(snapshot) = snapshot else {
        println!("The store has no snapshot that the release can read.");
        return Ok(());
    };
    let after = ansi_dispatch::Dispatch::entries_after(paths.dispatch(), snapshot.cursor)
        .map_err(session_backend_error)?;
    println!(
        "Snapshot: {}, with the first {} journal entries.",
        snapshot.path.display(),
        snapshot.cursor
    );
    println!(
        "Journal entries after the snapshot: {}. A return to the snapshot loses them.",
        after.entries
    );
    if after.sessions.is_empty() {
        println!("Sessions with entries after the snapshot: none.");
    } else {
        let shown: Vec<&str> = after.sessions.iter().take(20).map(String::as_str).collect();
        let more = after.sessions.len() - shown.len();
        println!(
            "Sessions with entries after the snapshot: {}{}",
            shown.join(", "),
            if more > 0 {
                format!(", and {more} more")
            } else {
                String::new()
            }
        );
    }
    println!(
        "To start the release on the snapshot: ansi runtime restart --previous --from-snapshot"
    );
    println!("The store as it is now then moves to one side. ansi does not remove it.");
    Ok(())
}

/// Reports what `restart --previous` would do, and changes nothing.
fn print_previous_check(
    paths: &RuntimePaths,
    report: &StatusReport,
    target: &ReleaseRecord,
    kept: &Result<GoBack, GoBackError>,
    json: bool,
) -> Result<u8, CliError> {
    let name = format!("{} ({})", target.ansi_version, target.short_digest());
    let release = ansi_dispatch::Release {
        ansi_version: target.ansi_version.clone(),
        base_epoch: target.base_epoch,
        projection_epoch: target.projection_epoch,
        journal_level: target.journal_level,
    };
    let layout = if paths.dispatch().exists() {
        Some(
            ansi_dispatch::Dispatch::inspect(paths.dispatch())
                .map_err(|error| session_backend_error(error.to_string()))?,
        )
    } else {
        None
    };
    let effect = layout.as_ref().map(|layout| layout.effect_of(&release));
    let refusal = kept.as_ref().err().map(ToString::to_string);
    if json {
        let check = serde_json::json!({
            "runtime": {"status": report.status, "ansi_version": report.ansi_version},
            "release": target,
            "store": layout,
            "effect": effect,
            "refusal": refusal,
        });
        println!("{}", serde_json::to_string(&check).map_err(io_error)?);
        return Ok(u8::from(refusal.is_some()));
    }
    println!("Restart check. Nothing is changed.");
    match &report.ansi_version {
        Some(version) => println!("Runtime: {}, version {version}", report.status.name()),
        None => println!("Runtime: {}", report.status.name()),
    }
    println!("Release to go back to: {name}");
    match kept {
        Ok(checked) => {
            println!(
                "Kept executables: {}, checked against their digests",
                checked
                    .runtime
                    .parent()
                    .unwrap_or(&checked.runtime)
                    .display()
            );
            if effect
                .as_ref()
                .is_some_and(|effect| effect.rebuilds_projections)
            {
                println!("Projections: built again from the journal");
            } else {
                println!("Projections: no change");
            }
            if let Some(runtime) = &report.runtime {
                println!(
                    "Turns that run: {}. A restart waits for them, up to its limit.",
                    runtime.active_agents
                );
                println!(
                    "Sessions that wait: {}. They stay parked.",
                    runtime.active_waits
                );
            }
            println!("Result: release {name} can serve the store. No journal entry is lost.");
            Ok(0)
        }
        Err(refusal @ GoBackError::JournalLevel { .. }) => {
            print_what_a_return_loses(paths, &name, refusal)?;
            println!("Result: release {name} cannot serve the store as it is.");
            Ok(1)
        }
        Err(refusal) => {
            println!("Result: release {name} cannot serve the store: {refusal}");
            Ok(1)
        }
    }
}

/// What `ansi runtime restart --check` reports. Nothing here is written.
#[derive(Debug, serde::Serialize)]
struct RestartCheck {
    /// The runtime that serves the store now, when one does.
    runtime: CheckedRuntime,
    /// The release a restart would start.
    executable: ansi_dispatch::Release,
    /// The store as it is on disk. Absent before a runtime first served it.
    store: Option<ansi_dispatch::StoreLayout>,
    /// What the executable does to the store. Absent without a store.
    effect: Option<ansi_dispatch::ReleaseEffect>,
    /// Work a restart touches. Absent when no runtime answers.
    work: Option<CheckedWork>,
    /// How the store sees the release of this executable. Absent when the
    /// executables or the release list cannot be read.
    release: Option<CheckedRelease>,
}

#[derive(Debug, serde::Serialize)]
struct CheckedRelease {
    /// The digest of the executables a restart would start.
    digest: String,
    /// Whether the store has a permanent release.
    store_has_permanent: bool,
    /// Whether a restart starts this release on trial: the store has a
    /// permanent release, and it is another release.
    starts_on_trial: bool,
    /// The trial period of the project, in seconds.
    trial_seconds: u64,
}

#[derive(Debug, serde::Serialize)]
struct CheckedRuntime {
    status: DaemonStatus,
    ansi_version: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct CheckedWork {
    /// Turns that run now. A restart interrupts them.
    turns_running: usize,
    /// Sessions parked on a wait. A restart leaves them parked.
    sessions_waiting: usize,
    /// Queue items by state.
    queue: std::collections::BTreeMap<String, usize>,
}

/// Reports what a restart with this executable would do, and changes nothing.
///
/// The store is read through a read-only connection and the runtime is only
/// asked for its status. Exits with a failure when this executable cannot
/// open the store, so a script can gate a restart on the check.
pub(super) fn run_restart_check(shared: SharedArgs, format: OutputFormat) -> Result<u8, CliError> {
    let paths = runtime_paths(&shared)?;
    let report = block_on(async { Ok(status_report(&paths).await) })?;
    let executable = ansi_dispatch::Release::current();
    let store = if paths.dispatch().exists() {
        Some(
            ansi_dispatch::Dispatch::inspect(paths.dispatch())
                .map_err(|error| session_backend_error(error.to_string()))?,
        )
    } else {
        None
    };
    let effect = store.as_ref().map(|store| store.effect_of(&executable));
    let release = checked_release(&shared, &paths, report.project_root.as_deref());
    let check = RestartCheck {
        runtime: CheckedRuntime {
            status: report.status,
            ansi_version: report.ansi_version.clone(),
        },
        work: report.runtime.as_ref().map(|runtime| CheckedWork {
            turns_running: runtime.active_agents,
            sessions_waiting: runtime.active_waits,
            queue: runtime.queue.clone(),
        }),
        executable,
        store,
        effect,
        release,
    };
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string(&check).map_err(io_error)?),
        OutputFormat::Text => print_restart_check(&check)?,
    }
    let refused = check
        .effect
        .as_ref()
        .is_some_and(|effect| effect.refusal.is_some());
    Ok(u8::from(refused))
}

/// Compares the release of this executable with the permanent release of
/// the store, and reads the trial period of the project.
fn checked_release(
    shared: &SharedArgs,
    paths: &RuntimePaths,
    served_workspace: Option<&std::path::Path>,
) -> Option<CheckedRelease> {
    let digest = own_release_digest()?;
    let list = ReleaseList::read(paths).ok()?.unwrap_or_default();
    let workspace = match served_workspace {
        Some(workspace) => workspace.to_path_buf(),
        None => shared.workspace().ok()?,
    };
    let trial_period = ProjectConfig::load(&workspace)
        .ok()?
        .trial_period
        .unwrap_or(DEFAULT_TRIAL_PERIOD);
    let another = list
        .permanent
        .as_ref()
        .is_some_and(|permanent| *permanent != digest);
    Some(CheckedRelease {
        digest,
        store_has_permanent: list.permanent.is_some(),
        starts_on_trial: another && !trial_period.is_zero(),
        trial_seconds: trial_period.as_secs(),
    })
}

/// Returns the digest of the release a start from this executable starts:
/// the runtime executable beside this executable and the `ansi` beside it.
fn own_release_digest() -> Option<String> {
    release_digest_at(&ansi_frontend::runtime_executable().ok()?).ok()
}

fn print_restart_check(check: &RestartCheck) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Restart check. Nothing is changed.")?;
    match &check.runtime.ansi_version {
        Some(version) => writeln!(
            stdout,
            "Runtime: {}, version {version}",
            check.runtime.status.name()
        )?,
        None => writeln!(stdout, "Runtime: {}", check.runtime.status.name())?,
    }
    writeln!(
        stdout,
        "This executable: version {}",
        check.executable.ansi_version
    )?;
    let (Some(store), Some(effect)) = (&check.store, &check.effect) else {
        writeln!(stdout, "Store: none yet. A restart has nothing to change.")?;
        return Ok(());
    };
    match &store.last_release {
        Some(release) => writeln!(
            stdout,
            "Store: last served by version {}, {} journal entries",
            release.ansi_version, store.journal_entries
        )?,
        None => writeln!(
            stdout,
            "Store: served by a release that recorded no version, {} journal entries",
            store.journal_entries
        )?,
    }
    if let Some(refusal) = &effect.refusal {
        writeln!(stdout, "Result: this executable cannot open the store.")?;
        writeln!(stdout, "Cause: {refusal}")?;
        return Ok(());
    }
    if effect.rebuilds_projections {
        writeln!(
            stdout,
            "Projections: built again from the journal (epoch {} to {})",
            store.projection_epoch, check.executable.projection_epoch
        )?;
    } else {
        writeln!(stdout, "Projections: no change")?;
    }
    if effect.journal_level_after > store.journal_level {
        writeln!(
            stdout,
            "Journal level: goes from {} to {}. The journal is saved first, as a snapshot in the state directory.",
            store.journal_level, effect.journal_level_after
        )?;
    } else {
        writeln!(stdout, "Journal level: stays at {}", store.journal_level)?;
    }
    if effect.can_go_back {
        writeln!(
            stdout,
            "Go back: possible. The release that served the store can open it again."
        )?;
    } else if effect.journal_level_after > store.journal_level {
        writeln!(
            stdout,
            "Go back: not possible. An older release cannot read the new journal level."
        )?;
    } else {
        writeln!(
            stdout,
            "Go back: not possible. The release that served the store refuses newer projections."
        )?;
    }
    if let Some(release) = &check.release {
        if release.starts_on_trial {
            writeln!(
                stdout,
                "Release: this executable is not the permanent release of the store. It starts on trial for {}.",
                span_text(
                    i64::try_from(release.trial_seconds)
                        .unwrap_or(i64::MAX)
                        .saturating_mul(1000)
                )
            )?;
        } else if !release.store_has_permanent {
            writeln!(
                stdout,
                "Release: the store has no permanent release. This executable becomes it."
            )?;
        } else if release.trial_seconds == 0 {
            writeln!(
                stdout,
                "Release: the trial period of the project is zero. This executable is permanent at once."
            )?;
        } else {
            writeln!(
                stdout,
                "Release: this executable is the permanent release of the store. No trial."
            )?;
        }
    }
    if let Some(work) = &check.work {
        writeln!(
            stdout,
            "Turns that run: {}. A restart waits for them, up to its limit.",
            work.turns_running
        )?;
        writeln!(
            stdout,
            "Sessions that wait: {}. They stay parked.",
            work.sessions_waiting
        )?;
        for (status, count) in &work.queue {
            writeln!(stdout, "  queue {status}: {count}")?;
        }
    }
    writeln!(stdout, "Result: this executable can serve the store.")?;
    Ok(())
}

/// Prints a span of time for a person: `58s`, `9m 58s`, `10m`, `1h 5m`.
fn span_text(milliseconds: i64) -> String {
    let seconds = milliseconds.max(0).div_euclid(1000);
    let (hours, minutes, seconds) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    let parts: Vec<String> = [(hours, "h"), (minutes, "m"), (seconds, "s")]
        .into_iter()
        .filter(|(count, _unit)| *count > 0)
        .map(|(count, unit)| format!("{count}{unit}"))
        .take(2)
        .collect();
    if parts.is_empty() {
        "0s".to_owned()
    } else {
        parts.join(" ")
    }
}

fn plural(turns: usize) -> &'static str {
    if turns == 1 { "turn" } else { "turns" }
}

/// Prints a wait the way `--within` takes it.
fn wait_text(wait: std::time::Duration) -> String {
    let seconds = wait.as_secs();
    if seconds >= 3600 && seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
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
        if runtime.draining {
            writeln!(
                stdout,
                "Draining: no new turn starts until a restart or the end of the drain"
            )?;
        }
        for (status, count) in &runtime.queue {
            writeln!(stdout, "  queue {status}: {count}")?;
        }
    }
    if let Some(releases) = &report.releases {
        for (role, record) in [
            ("Permanent release", releases.permanent()),
            ("Previous release", releases.previous()),
        ] {
            let Some(record) = record else { continue };
            let kept = match &record.keep_error {
                None => "kept".to_owned(),
                Some(cause) => format!("not kept: {cause}"),
            };
            writeln!(
                stdout,
                "{role}: {} ({}), {kept}",
                record.ansi_version,
                record.short_digest()
            )?;
        }
        if let (Some(trial), Some(record)) = (&releases.trial, releases.on_trial()) {
            let remaining = trial.until_ms.saturating_sub(ansi_frontend::now_ms());
            let state = if let Some(cause) = &trial.unhealthy {
                format!("not healthy: {cause}. Its next start uses the permanent release")
            } else if releases.go_back_due {
                "its start before failed. The next start uses the permanent release".to_owned()
            } else if report.status != DaemonStatus::Running {
                "its trial continues at the next start".to_owned()
            } else if trial.serving_since_ms.is_none() {
                // The permanent release runs in its place.
                "its start before failed. The permanent release serves the store now, and the trial continues at the next start".to_owned()
            } else if remaining > 0 {
                format!("becomes permanent in {}", span_text(remaining))
            } else {
                "becomes permanent when it is healthy".to_owned()
            };
            writeln!(
                stdout,
                "Trial release: {} ({}), {state}",
                record.ansi_version,
                record.short_digest()
            )?;
        }
        if let Some(last) = releases.failures.last() {
            writeln!(
                stdout,
                "Failed starts: {} of release {} in the last {} minutes. Last cause: {}",
                releases.failures.len(),
                last.digest.get(..12).unwrap_or(&last.digest),
                TRIAL_FAILURE_WINDOW.as_secs() / 60,
                last.cause
            )?;
        }
        if let Some(failed) = &releases.failed {
            writeln!(
                stdout,
                "Failed release: {} ({}). It does not start again until a restart with it. Cause: {}",
                failed.ansi_version,
                failed.digest.get(..12).unwrap_or(&failed.digest),
                failed.cause
            )?;
        }
    }
    if let Some(releases) = &report.releases {
        // A release that a person restarted with, and that did not start on
        // this store yet, has no record.
        if let Some(serving) = releases
            .serving_digest()
            .filter(|digest| releases.record(digest).is_none())
        {
            writeln!(
                stdout,
                "Serving release: {}. It did not start yet. Until its client starts it, the permanent release serves the store",
                serving.get(..12).unwrap_or(serving)
            )?;
        }
        for moved in &releases.set_aside {
            writeln!(stdout, "Store set aside: {}", moved.display())?;
        }
    }
    for snapshot in report.releases.iter().flat_map(|list| &list.snapshots) {
        writeln!(
            stdout,
            "Snapshot: the journal before level {}, {} entries, {}",
            snapshot.for_level,
            snapshot.cursor,
            snapshot.path.display()
        )?;
    }
    if let Some(refusal) = &report.go_back_refusal {
        writeln!(stdout, "Go back: not possible. {refusal}")?;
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
