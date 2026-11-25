//! `ansi learn`: mines friction from durable sessions in the runtime database,
//! stages agent upgrades through CoW `StagedWorkspace` + `WriteScope`, and runs
//! a real, steerable `ansi` session before validating and landing changes.

use std::io::{self, BufRead, IsTerminal, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use ansi_worktree::StageLandingOutcome;
use clap::Args;
use serde_json::json;

use crate::host::configure_session_evidence;
use crate::host::learn::{
    FrictionReport, LEARN_SESSION_PREFIX, LearnDiff, LearnFilter, LearnStage, LearnTarget,
    LearnWatermarkStore, ValidationReport, build_learn_instructions, build_learn_prompt,
    extract_friction, friction::since_cutoff_ms, parse_since_duration, resolve_learn_target,
    validate_staged_changes, write_evidence_bundle,
};
use crate::host::{InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext};
use crate::interpreter::{InterpreterRequest, SessionHost, StepBudget, TurnOutcome};

use super::args::SharedArgs;
use super::inspect::{open_dispatch, revision_store};
use super::output::{CliOutput, EventEncoding, submit_interpreter_request};
use super::session::{CancellationSignal, Signals, served_socket};
use super::{CliError, io_error, session_backend_error, usage_error};

/// Command-line arguments for `ansi learn`.
#[derive(Debug, Args)]
pub(super) struct LearnArgs {
    #[arg(
        long,
        conflicts_with = "sessions",
        help = "Learn from the most recent matching session"
    )]
    pub(super) last: bool,
    #[arg(
        long = "session",
        value_name = "SESSION",
        help = "Learn from specific session(s) by ID, name, or prefix (repeatable)"
    )]
    pub(super) sessions: Vec<String>,
    #[arg(
        long,
        value_name = "SLUG",
        help = "Target agent slug to evolve (defaults to inferred agent or ~/.ansi/agents/default)"
    )]
    pub(super) agent: Option<String>,
    #[arg(
        long,
        value_name = "PROFILE",
        help = "Filter sessions by model profile"
    )]
    pub(super) model: Option<String>,
    #[arg(
        long,
        help = "Inspect sessions across all workspaces in the runtime database"
    )]
    pub(super) all: bool,
    #[arg(
        long,
        value_name = "DURATION",
        help = "Override the watermark with a lookback window (e.g. 7d, 24h, 30m)"
    )]
    pub(super) since: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["branch", "dry_run"],
        help = "Non-interactively validate and land staged edits via 3-way merge"
    )]
    pub(super) apply: bool,
    #[arg(
        long,
        value_name = "BRANCH",
        conflicts_with_all = ["apply", "dry_run"],
        help = "Non-interactively validate and export staged edits onto a Git branch"
    )]
    pub(super) branch: Option<String>,
    #[arg(
        long,
        help = "Extract and print the friction digest without launching a learning session"
    )]
    pub(super) dry_run: bool,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

pub(super) fn run_learn(args: LearnArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    let workspace = shared.workspace()?;

    let since_ms = match &args.since {
        Some(raw) => {
            let duration =
                parse_since_duration(raw).map_err(|error| usage_error(error.to_string()))?;
            Some(since_cutoff_ms(duration))
        }
        None => None,
    };

    if !database.exists() {
        return report_no_sessions(args.json, "no runtime database yet; run ansi first");
    }

    let workspace_filter = if args.all {
        None
    } else {
        Some(workspace.clone())
    };
    let watermark_agent_key = args.agent.as_deref().unwrap_or("*");
    let mut watermarks = LearnWatermarkStore::load(&database).map_err(session_backend_error)?;
    let use_watermark = !args.last && args.sessions.is_empty() && since_ms.is_none();
    let after_cursor = if use_watermark {
        watermarks.get(workspace_filter.as_deref(), watermark_agent_key)
    } else {
        None
    };

    let filter = LearnFilter {
        workspace: workspace_filter.clone(),
        sessions: args.sessions.clone(),
        last: args.last,
        agent: args.agent.clone(),
        model: args.model.clone(),
        after_cursor,
        since_ms,
    };

    let dispatch = open_dispatch(&database)?;
    let revisions = revision_store(&database);
    let report = extract_friction(&dispatch, &revisions, &filter).map_err(session_backend_error)?;
    let target = resolve_learn_target(
        &workspace,
        args.agent.as_deref(),
        report.inferred_agent.as_deref(),
    )
    .map_err(session_backend_error)?;

    if args.dry_run {
        print_dry_run(&report, &target, args.json)?;
        return Ok(0);
    }

    if report.sessions.is_empty() {
        return report_no_sessions(
            args.json,
            "no new sessions match the learn filter (use --last, --session, or --since to inspect earlier runs)",
        );
    }

    let bundle = write_evidence_bundle(&dispatch, &report).map_err(session_backend_error)?;
    drop(dispatch);

    let stage = LearnStage::begin(target.clone()).map_err(session_backend_error)?;
    let instructions = build_learn_instructions(&target, bundle.dir.path());
    let short_id = uuid::Uuid::new_v4().simple().to_string();
    let short_id = &short_id[..8];
    let initial_name = format!("{LEARN_SESSION_PREFIX}{}-{short_id}", target.slug);

    let config = InteractiveConfig {
        workspace: workspace.clone(),
        database: database.clone(),
        agent: InteractiveAgent::Raw {
            instructions: Some(instructions),
        },
        model: None,
        session: None,
        name: Some(initial_name),
        step_budget: StepBudget::Unlimited,
    };

    let mut host = match served_socket(&database)? {
        Some(socket) => InteractiveHost::attach(config, &socket),
        None => InteractiveHost::open(config),
    }
    .map_err(session_backend_error)?;

    host.configure_invocation(
        InvocationContext::Standalone {
            cwd: stage.work_path(),
        },
        None,
    )
    .map_err(session_backend_error)?;

    let _mounted = configure_session_evidence(&database, host.session_name(), bundle.ninep_files);

    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::register(
        host.cancellation_flag(),
        Arc::clone(&received),
        Signals::Interrupt,
    )?;

    let initial_prompt = build_learn_prompt(&report, &target);
    let mut output = CliOutput::one_shot(host.next_turn(), EventEncoding::Rendered);
    let turn_outcome = run_learn_turn(&mut host, &mut output, initial_prompt, !args.json)?;
    if turn_outcome != TurnOutcome::Succeeded {
        let _ = host.rename(Some(&format!(
            "{LEARN_SESSION_PREFIX}{}-discarded-{short_id}",
            target.slug
        )));
        stage.abort();
        return Err(session_backend_error(format!(
            "learning session did not finish cleanly ({turn_outcome:?}); staged changes discarded"
        )));
    }

    let interactive =
        !args.apply && args.branch.is_none() && !args.json && io::stdin().is_terminal();

    loop {
        let diff = match stage.diff() {
            Ok(diff) => diff,
            Err(error) => {
                if interactive {
                    eprintln!("\nScope validation error: {error}");
                    if let Some(steering) = read_review_action(false)? {
                        let _ = run_learn_turn(&mut host, &mut output, steering, true)?;
                        continue;
                    }
                }
                let _ = host.rename(Some(&format!(
                    "{LEARN_SESSION_PREFIX}{}-invalid-{short_id}",
                    target.slug
                )));
                stage.abort();
                return Err(session_backend_error(error));
            }
        };

        let validation = validate_staged_changes(
            &stage.work_path(),
            &target.slug,
            &diff.files,
            &diff.unified_diff,
        );

        if diff.is_empty() {
            let _ = host.rename(Some(&format!(
                "{LEARN_SESSION_PREFIX}{}-applied-{short_id}",
                target.slug
            )));
            if report.highest_cursor > 0 {
                advance_watermarks(
                    &mut watermarks,
                    workspace_filter.as_deref(),
                    watermark_agent_key,
                    &target.slug,
                    report.highest_cursor,
                    &database,
                )?;
            }
            stage.abort();
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "outcome": "no_changes",
                        "target_agent": target.slug,
                        "sessions_reviewed": report.sessions.len(),
                        "friction_items": report.items.len(),
                        "learn_session": host.session_name(),
                    }))
                    .map_err(io_error)?
                );
            } else {
                println!("No agent changes proposed.");
            }
            return Ok(0);
        }

        if args.apply || args.branch.is_some() {
            if !validation.is_ok() {
                let _ = host.rename(Some(&format!(
                    "{LEARN_SESSION_PREFIX}{}-invalid-{short_id}",
                    target.slug
                )));
                let errors = validation.errors.join("; ");
                stage.abort();
                return Err(session_backend_error(format!(
                    "staged changes failed validation: {errors}"
                )));
            }
            return finish_landing(
                stage,
                &mut host,
                &mut watermarks,
                LandingContext {
                    target: &target,
                    report: &report,
                    diff: &diff,
                    validation: &validation,
                    branch: args.branch.as_deref(),
                    as_json: args.json,
                    short_id,
                    workspace_filter: workspace_filter.as_deref(),
                    watermark_agent_key,
                    database: &database,
                },
            );
        }

        if !interactive {
            let _ = host.rename(Some(&format!(
                "{LEARN_SESSION_PREFIX}{}-discarded-{short_id}",
                target.slug
            )));
            stage.abort();
            print_non_interactive_preview(
                &target,
                &report,
                &diff,
                &validation,
                host.session_name(),
                args.json,
            )?;
            return Ok(0);
        }

        print_review_summary(&target, &report, &diff, &validation)?;
        match read_review_action(validation.is_ok())? {
            Some(action) if action == "__APPLY__" => {
                return finish_landing(
                    stage,
                    &mut host,
                    &mut watermarks,
                    LandingContext {
                        target: &target,
                        report: &report,
                        diff: &diff,
                        validation: &validation,
                        branch: None,
                        as_json: false,
                        short_id,
                        workspace_filter: workspace_filter.as_deref(),
                        watermark_agent_key,
                        database: &database,
                    },
                );
            }
            Some(steering) => {
                let _ = run_learn_turn(&mut host, &mut output, steering, true)?;
            }
            None => {
                let _ = host.rename(Some(&format!(
                    "{LEARN_SESSION_PREFIX}{}-discarded-{short_id}",
                    target.slug
                )));
                stage.abort();
                println!(
                    "Discarded staged changes (learn session {} preserved in journal).",
                    host.session_name()
                );
                return Ok(0);
            }
        }
    }
}

fn run_learn_turn(
    host: &mut InteractiveHost,
    output: &mut CliOutput,
    prompt: String,
    render_to_terminal: bool,
) -> Result<TurnOutcome, CliError> {
    let turn = host.next_turn();
    if render_to_terminal {
        let action = submit_interpreter_request(
            host,
            InterpreterRequest::Text(prompt),
            Some(turn),
            turn,
            output,
            None,
        )?;
        Ok(action.completion)
    } else {
        let mut completion = TurnOutcome::Succeeded;
        host.submit(InterpreterRequest::Text(prompt), &mut |event| {
            if let crate::interpreter::InterpreterEvent::TurnFinished { outcome, .. } = event {
                completion = outcome;
            }
        })
        .map_err(session_backend_error)?;
        Ok(completion)
    }
}

struct LandingContext<'a> {
    target: &'a LearnTarget,
    report: &'a FrictionReport,
    diff: &'a LearnDiff,
    validation: &'a ValidationReport,
    branch: Option<&'a str>,
    as_json: bool,
    short_id: &'a str,
    workspace_filter: Option<&'a Path>,
    watermark_agent_key: &'a str,
    database: &'a Path,
}

fn finish_landing(
    stage: LearnStage,
    host: &mut InteractiveHost,
    watermarks: &mut LearnWatermarkStore,
    ctx: LandingContext<'_>,
) -> Result<u8, CliError> {
    let LandingContext {
        target,
        report,
        diff,
        validation,
        branch,
        as_json,
        short_id,
        workspace_filter,
        watermark_agent_key,
        database,
    } = ctx;
    let landing = match branch {
        Some(branch_name) => {
            let base_branch = current_git_branch(&target.root).unwrap_or_else(|| "main".to_owned());
            let message = format!(
                "ansi learn: evolve agent {} from {} session(s)",
                target.slug,
                report.sessions.len()
            );
            stage
                .land_branch(&base_branch, branch_name, &message)
                .map_err(session_backend_error)?
        }
        None => stage.land_apply().map_err(session_backend_error)?,
    };

    let _ = host.rename(Some(&format!(
        "{LEARN_SESSION_PREFIX}{}-applied-{short_id}",
        target.slug
    )));
    if report.highest_cursor > 0 {
        advance_watermarks(
            watermarks,
            workspace_filter,
            watermark_agent_key,
            &target.slug,
            report.highest_cursor,
            database,
        )?;
    }

    if as_json {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "outcome": if branch.is_some() { "branched" } else { "applied" },
                "branch": branch,
                "target_agent": target.slug,
                "target_root": target.root,
                "files": diff.files,
                "warnings": validation.warnings,
                "sessions_reviewed": report.sessions.len(),
                "highest_cursor": report.highest_cursor,
                "learn_session": host.session_name(),
                "landing": landing_label(&landing),
            }))
            .map_err(io_error)?
        );
    } else {
        println!(
            "\nApplied {} file(s) to {} (agent `{}`):",
            diff.files.len(),
            target.root.display(),
            target.slug
        );
        for file in &diff.files {
            println!("  - {file}");
        }
        if let Some(branch_name) = branch {
            println!("Published on Git branch `{branch_name}`.");
        }
        for warning in &validation.warnings {
            println!("warning: {warning}");
        }
    }
    Ok(0)
}

fn advance_watermarks(
    watermarks: &mut LearnWatermarkStore,
    workspace_filter: Option<&Path>,
    watermark_agent_key: &str,
    target_slug: &str,
    highest_cursor: u64,
    database: &Path,
) -> Result<(), CliError> {
    watermarks.advance(workspace_filter, watermark_agent_key, highest_cursor);
    watermarks.advance(workspace_filter, target_slug, highest_cursor);
    watermarks.save(database).map_err(session_backend_error)
}

fn landing_label(outcome: &StageLandingOutcome) -> &'static str {
    match outcome {
        StageLandingOutcome::NoChanges => "no_changes",
        StageLandingOutcome::Staged { .. } => "staged",
        StageLandingOutcome::Applied { .. } => "applied",
        StageLandingOutcome::Git { .. } => "git",
    }
}

fn current_git_branch(root: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if name.is_empty() || name == "HEAD" {
        None
    } else {
        Some(name)
    }
}

fn report_no_sessions(as_json: bool, message: &str) -> Result<u8, CliError> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "outcome": "no_sessions",
                "message": message,
                "sessions": [],
                "items": [],
            }))
            .map_err(io_error)?
        );
    } else {
        println!("{message}");
    }
    Ok(0)
}

fn print_dry_run(
    report: &FrictionReport,
    target: &LearnTarget,
    as_json: bool,
) -> Result<(), CliError> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "target_agent": target.slug,
                "target_root": target.root,
                "is_global": target.is_global,
                "report": report,
            }))
            .map_err(io_error)?
        );
        return Ok(());
    }
    println!("Target agent: {} ({})", target.slug, target.root.display());
    println!(
        "Sessions: {}, friction signals: {}, highest cursor: {}",
        report.sessions.len(),
        report.items.len(),
        report.highest_cursor
    );
    for item in &report.items {
        println!(
            "  [{}] session={} cursor={}: {}",
            item.kind.as_str(),
            item.session_id,
            item.cursor,
            item.summary
        );
    }
    Ok(())
}

fn print_review_summary(
    target: &LearnTarget,
    report: &FrictionReport,
    diff: &LearnDiff,
    validation: &ValidationReport,
) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    writeln!(
        stdout,
        "\n--- Proposed changes for agent `{}` ({}) ---",
        target.slug,
        target.root.display()
    )?;
    writeln!(
        stdout,
        "Cited sessions: {}",
        report
            .sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )?;
    writeln!(stdout, "Touched files: {}", diff.files.join(", "))?;
    if !validation.warnings.is_empty() {
        for warning in &validation.warnings {
            writeln!(stdout, "warning: {warning}")?;
        }
    }
    if !validation.errors.is_empty() {
        for error in &validation.errors {
            writeln!(stdout, "validation error: {error}")?;
        }
    }
    writeln!(stdout, "\n{}", diff.unified_diff)?;
    Ok(())
}

fn print_non_interactive_preview(
    target: &LearnTarget,
    report: &FrictionReport,
    diff: &LearnDiff,
    validation: &ValidationReport,
    session_id: &str,
    as_json: bool,
) -> Result<(), CliError> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "outcome": "discarded",
                "note": "non-interactive run without --apply or --branch; stage discarded",
                "target_agent": target.slug,
                "target_root": target.root,
                "files": diff.files,
                "diff": diff.unified_diff,
                "validation": validation,
                "sessions_reviewed": report.sessions.len(),
                "learn_session": session_id,
            }))
            .map_err(io_error)?
        );
    } else {
        print_review_summary(target, report, diff, validation)?;
        println!(
            "Non-interactive mode without --apply or --branch: discarded staged changes (session {session_id} preserved in journal)."
        );
    }
    Ok(())
}

/// Prompts the user for apply, discard, or inline steering feedback.
/// Returns `Ok(Some("__APPLY__"))` to apply, `Ok(None)` to discard, or
/// `Ok(Some(feedback))` to steer the live learning session.
fn read_review_action(can_apply: bool) -> Result<Option<String>, CliError> {
    loop {
        let prompt = if can_apply {
            "Action [a=apply, d=discard, or type steering feedback]: "
        } else {
            "Action [d=discard, or type steering feedback to fix validation errors]: "
        };
        print!("{prompt}");
        io::stdout().flush()?;
        let mut line = String::new();
        let bytes = io::stdin().lock().read_line(&mut line)?;
        if bytes == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "d" | "discard" | "q" | "quit" | "n" | "no" => return Ok(None),
            "a" | "apply" | "y" | "yes" => {
                if can_apply {
                    return Ok(Some("__APPLY__".to_owned()));
                }
                eprintln!(
                    "Cannot apply while validation errors remain; enter steering feedback or `d` to discard."
                );
            }
            _ => return Ok(Some(trimmed.to_owned())),
        }
    }
}
