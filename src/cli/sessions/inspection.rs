//! Renders `ansi sessions show` from a stored snapshot.
//!
//! The turn-oriented views are the same [`InterpreterInspection`] payloads the
//! REPL emits, built by the shared transcript adapter and printed by the shared
//! renderer, so a stored turn reads exactly like it did live. Only the
//! event-oriented pagination is specific to this command.

use std::num::NonZeroUsize;
use std::path::Path;

use serde_json::{Value, json};

use crate::interpreter::InterpreterInspection;
use crate::interpreter::inspect::TranscriptInspector;
use crate::runtime::journal::SessionEvent;
use crate::store::journal::{SessionSnapshot, SessionSummary};
use crate::transcript::{SessionError, SessionInput, TranscriptEntry, TranscriptEventId};
use crate::ui::line::render_inspection;

use super::super::output::recorded_output_value;
use super::super::{
    CliError, encode_cli_json, is_human_stdout, session_backend_error, usage_error,
};
use super::{SessionShowArgs, format_session_age, snapshot_state};

const SCHEMA: &str = "ansi.session_inspection.v3";

enum ShowView {
    Inspection(InterpreterInspection),
    Events(EventsPage),
}

struct EventsPage {
    entries: Vec<(TranscriptEntry, Vec<SessionEvent>)>,
    next_after: u64,
}

pub(super) fn render_session_inspection(
    workspace_root: &Path,
    snapshot: &SessionSnapshot,
    args: &SessionShowArgs,
    json_output: bool,
) -> Result<(), CliError> {
    let view = if args.events {
        ShowView::Events(events_page(snapshot, args.after, args.limit)?)
    } else {
        ShowView::Inspection(select_inspection(snapshot, args)?)
    };
    if json_output {
        let view = match &view {
            ShowView::Inspection(inspection) => {
                serde_json::to_value(inspection).map_err(|error| {
                    session_backend_error(format!("could not encode view: {error}"))
                })?
            }
            ShowView::Events(page) => events_value(snapshot, page),
        };
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": SCHEMA,
                "session": session_value(workspace_root, &snapshot.summary),
                "view": view,
            }))?
        );
        return Ok(());
    }
    match &view {
        ShowView::Inspection(inspection) => {
            if let InterpreterInspection::History(_turns) = inspection {
                print_session_header(&snapshot.summary);
            }
            println!("{}", render_inspection(inspection));
        }
        ShowView::Events(page) => print_events(snapshot, page),
    }
    if is_human_stdout() {
        let session = snapshot
            .summary
            .name
            .as_deref()
            .unwrap_or(&snapshot.summary.id);
        println!(
            "\nNext step:\n  Resume this session: ansi --resume {}",
            shell_words::join([session])
        );
    }
    Ok(())
}

fn select_inspection(
    snapshot: &SessionSnapshot,
    args: &SessionShowArgs,
) -> Result<InterpreterInspection, CliError> {
    let inspector = TranscriptInspector::new(&snapshot.log, |id| snapshot.entry_events(id));
    let selected = selected_turn(&inspector, args)?;
    if args.output {
        let Some(turn) = selected else {
            return Err(usage_error("--output requires a selected turn"));
        };
        let output = inspector
            .command_output(turn)
            .map_err(session_backend_error)?;
        let Some(output) = output else {
            return Err(usage_error(format!("turn {turn} does not exist")));
        };
        return Ok(InterpreterInspection::CommandOutput(Box::new(output)));
    }
    if args.request {
        let attempt = inspector.request(selected).map_err(session_backend_error)?;
        let Some(attempt) = attempt else {
            let message = match selected {
                Some(turn) => format!("turn {turn} has no model request"),
                None => "session has no committed model request".to_owned(),
            };
            return Err(usage_error(message));
        };
        let turn = selected.unwrap_or_else(|| inspector.history().len() as u64);
        return Ok(InterpreterInspection::Request(Box::new(
            crate::interpreter::inspect::request_inspection(turn, &attempt),
        )));
    }
    if let Some(number) = selected {
        let Some(turn) = inspector.turn(number) else {
            return Err(usage_error(format!("turn {number} does not exist")));
        };
        return Ok(InterpreterInspection::Turn(Box::new(turn)));
    }
    Ok(InterpreterInspection::History(inspector.history()))
}

fn selected_turn<F>(
    inspector: &TranscriptInspector<'_, F>,
    args: &SessionShowArgs,
) -> Result<Option<u64>, CliError>
where
    F: Fn(TranscriptEventId) -> Result<Vec<SessionEvent>, SessionError>,
{
    if let Some(turn) = args.turn {
        if inspector.turn(turn).is_none() {
            return Err(usage_error(format!("turn {turn} does not exist")));
        }
        return Ok(Some(turn));
    }
    if args.last {
        let Some(turn) = inspector.last_turn() else {
            return Err(usage_error("session has no numbered turns"));
        };
        return Ok(Some(turn));
    }
    Ok(None)
}

fn session_value(workspace_root: &Path, summary: &SessionSummary) -> Value {
    json!({
        "id": summary.id,
        "name": summary.name,
        "workspace_root": workspace_root,
        "preview": summary.preview,
        "created_at_millis": summary.created_at_millis,
        "updated_at_millis": summary.updated_at_millis,
        "head_event": summary.last_event,
        "snapshot_state": snapshot_state(summary.checkpoint_count),
        "checkpoint_count": summary.checkpoint_count,
    })
}

fn print_session_header(summary: &SessionSummary) {
    let name = summary.name.as_deref().unwrap_or("(unnamed)");
    println!("session  {}  {name}", summary.id);
    println!("updated  {}", format_session_age(summary.updated_at_millis));
    println!("state    {}", snapshot_state(summary.checkpoint_count));
    match summary.last_event {
        Some(event) => println!("head     event {event}"),
        None => println!("head     none"),
    }
    println!();
}

fn events_page(
    snapshot: &SessionSnapshot,
    after: Option<u64>,
    limit: Option<NonZeroUsize>,
) -> Result<EventsPage, CliError> {
    let after = after.unwrap_or_default();
    let mut entries = Vec::new();
    let mut next_after = after;
    for entry in snapshot.log.active_events() {
        if entry.id.0 <= after {
            continue;
        }
        if let Some(limit) = limit
            && entries.len() == limit.get()
        {
            break;
        }
        let events = snapshot
            .entry_events(entry.id)
            .map_err(session_backend_error)?;
        next_after = entry.id.0;
        entries.push((entry.clone(), events));
    }
    Ok(EventsPage {
        entries,
        next_after,
    })
}

fn events_value(snapshot: &SessionSnapshot, page: &EventsPage) -> Value {
    let mut events = Vec::new();
    for (entry, agent_events) in &page.entries {
        let mut outputs = Vec::new();
        for output in &entry.output {
            outputs.push(recorded_output_value(output));
        }
        let mut journal = Vec::new();
        for event in agent_events {
            journal.push(session_event_value(event));
        }
        events.push(json!({
            "event": entry.id.0,
            "parent_event": event_number(entry.parent),
            "turn": entry.turn,
            "input": session_input_value(&entry.input),
            "outputs": outputs,
            "journal": journal,
        }));
    }
    let mut checkpoints = Vec::new();
    for checkpoint in &snapshot.checkpoints {
        checkpoints.push(session_event_value(checkpoint));
    }
    json!({
        "kind": "events",
        "data": {
            "events": events,
            "checkpoints": checkpoints,
            "next_after": page.next_after,
        },
    })
}

fn print_events(snapshot: &SessionSnapshot, page: &EventsPage) {
    for (entry, _agent_events) in &page.entries {
        match entry.turn {
            Some(turn) => println!(
                "event {}  turn {turn}  {}",
                entry.id.0,
                entry.input.display()
            ),
            None => println!("event {}  {}", entry.id.0, entry.input.display()),
        }
    }
    for checkpoint in &snapshot.checkpoints {
        println!("checkpoint  {}", session_event_kind(checkpoint));
    }
}

fn session_input_value(input: &SessionInput) -> Value {
    match input {
        SessionInput::Text(text) => json!({"kind": "text", "text": text}),
        SessionInput::Shell(command) => json!({"kind": "shell", "command": command}),
        SessionInput::Diff => json!({"kind": "diff"}),
        SessionInput::Recovery => json!({"kind": "recovery"}),
    }
}

fn session_event_value(event: &SessionEvent) -> Value {
    let kind = session_event_kind(event);
    match event {
        SessionEvent::ModelAttemptPrepared(attempt) => json!({"kind": kind, "attempt": attempt}),
        SessionEvent::ModelOutputReceived(output) => json!({"kind": kind, "output": output}),
        SessionEvent::ModelAttemptFailed(failure) => json!({"kind": kind, "failure": failure}),
        SessionEvent::ModelResponded(response) => json!({"kind": kind, "response": response}),
        SessionEvent::ActionExecuted(execution) => json!({"kind": kind, "execution": execution}),
        SessionEvent::EffectRecorded(effect) => json!({"kind": kind, "effect": effect}),
        SessionEvent::ContextTransformed(transform) => {
            json!({"kind": kind, "transform": transform})
        }
        SessionEvent::MessageAppended(message) => json!({"kind": kind, "message": message}),
        SessionEvent::KnowledgeObserved(observation) => {
            json!({"kind": kind, "observation": observation})
        }
        SessionEvent::UserActionRecorded(action) => json!({"kind": kind, "action": action}),
        SessionEvent::StepStarted(turn) => json!({"kind": kind, "turn": turn}),
        SessionEvent::StateChanged(state) => json!({"kind": kind, "state": state}),
        SessionEvent::SkillCatalogObserved(catalog) => json!({"kind": kind, "catalog": catalog}),
        SessionEvent::SkillActivated(activation) => json!({"kind": kind, "activation": activation}),
        SessionEvent::SkillResourceRead(resource) => json!({"kind": kind, "resource": resource}),
    }
}

const fn session_event_kind(event: &SessionEvent) -> &'static str {
    match event {
        SessionEvent::ModelAttemptPrepared(_attempt) => "model_attempt_prepared",
        SessionEvent::ModelOutputReceived(_output) => "model_output_received",
        SessionEvent::ModelAttemptFailed(_failure) => "model_attempt_failed",
        SessionEvent::ModelResponded(_response) => "model_responded",
        SessionEvent::ActionExecuted(_execution) => "action_executed",
        SessionEvent::EffectRecorded(_effect) => "effect_recorded",
        SessionEvent::ContextTransformed(_transform) => "context_transformed",
        SessionEvent::MessageAppended(_message) => "message_appended",
        SessionEvent::KnowledgeObserved(_observation) => "knowledge_observed",
        SessionEvent::UserActionRecorded(_action) => "user_action_recorded",
        SessionEvent::StepStarted(_turn) => "turn_started",
        SessionEvent::StateChanged(_state) => "state_changed",
        SessionEvent::SkillCatalogObserved(_catalog) => "skill_catalog_observed",
        SessionEvent::SkillActivated(_activation) => "skill_activated",
        SessionEvent::SkillResourceRead(_resource) => "skill_resource_read",
    }
}

fn event_number(event: Option<TranscriptEventId>) -> Option<u64> {
    event.map(|event| event.0)
}
