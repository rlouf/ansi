//! `ansi learn`: mines friction from durable sessions in the runtime database
//! and runs a steerable `ansi` session directly against the target agent
//! directory, validating the resulting agent manifest and scripts.

use std::io::{self, BufRead, IsTerminal, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use clap::Args;
use serde_json::json;

use crate::host::configure_session_evidence;
use crate::host::{InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext};
use crate::interpreter::{InterpreterRequest, SessionHost, StepBudget, TurnOutcome};
use crate::learn::{
    FrictionReport, LEARN_SESSION_PREFIX, LearnFilter, LearnTarget, LearnWatermarkStore,
    ValidationReport, build_learn_instructions, build_learn_prompt, extract_friction,
    friction::since_cutoff_ms, parse_since_duration, resolve_learn_target, validate_agent_target,
    write_evidence_bundle,
};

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
            cwd: target.root.clone(),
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
        return Err(session_backend_error(format!(
            "learning session did not finish cleanly ({turn_outcome:?})"
        )));
    }

    let interactive = !args.json && io::stdin().is_terminal();

    loop {
        let validation = validate_agent_target(&target.root, &target.slug);

        if !validation.is_ok() {
            if interactive {
                print_validation(&target, &validation)?;
                if let Some(steering) = read_steering_input()? {
                    let _ = run_learn_turn(&mut host, &mut output, steering, true)?;
                    continue;
                }
            }
            let _ = host.rename(Some(&format!(
                "{LEARN_SESSION_PREFIX}{}-invalid-{short_id}",
                target.slug
            )));
            let errors = validation.errors.join("; ");
            return Err(session_backend_error(format!(
                "learned agent failed validation: {errors}"
            )));
        }

        let _ = host.rename(Some(&format!(
            "{LEARN_SESSION_PREFIX}{}-completed-{short_id}",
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

        if args.json {
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "outcome": "completed",
                    "target_agent": target.slug,
                    "target_root": target.root,
                    "warnings": validation.warnings,
                    "sessions_reviewed": report.sessions.len(),
                    "highest_cursor": report.highest_cursor,
                    "learn_session": host.session_name(),
                }))
                .map_err(io_error)?
            );
        } else {
            for warning in &validation.warnings {
                println!("warning: {warning}");
            }
        }
        return Ok(0);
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

fn print_validation(target: &LearnTarget, validation: &ValidationReport) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    writeln!(
        stdout,
        "\n--- Validation errors for agent `{}` ({}) ---",
        target.slug,
        target.root.display()
    )?;
    for warning in &validation.warnings {
        writeln!(stdout, "warning: {warning}")?;
    }
    for error in &validation.errors {
        writeln!(stdout, "validation error: {error}")?;
    }
    Ok(())
}

fn read_steering_input() -> Result<Option<String>, CliError> {
    loop {
        print!("Enter steering feedback to fix validation errors, or `q` to stop: ");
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
            "q" | "quit" | "d" | "discard" => return Ok(None),
            _ => return Ok(Some(trimmed.to_owned())),
        }
    }
}
