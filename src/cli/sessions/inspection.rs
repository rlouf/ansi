use super::*;

pub(super) fn render_session_inspection(
    workspace_root: &std::path::Path,
    snapshot: &SessionSnapshot,
    args: &SessionShowArgs,
    json_output: bool,
) -> Result<(), CliError> {
    if json_output {
        let view = inspection_view(snapshot, args)?;
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": "ansi.session_inspection.v2",
                "session": inspection_session_value(workspace_root, &snapshot.summary),
                "view": view,
            }))?
        );
        return Ok(());
    }
    render_inspection_human(snapshot, args)?;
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

fn inspection_session_value(workspace_root: &std::path::Path, summary: &SessionSummary) -> Value {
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

fn inspection_view(snapshot: &SessionSnapshot, args: &SessionShowArgs) -> Result<Value, CliError> {
    if args.events {
        return events_view(snapshot, args.after, args.limit);
    }
    let selected = selected_turn(snapshot, args)?;
    if args.output {
        let Some(entry) = selected else {
            return Err(usage_error("--output requires a selected turn"));
        };
        let entry = hydrated_entry(snapshot, entry)?;
        let mut commands = Vec::new();
        for command in session_command_observations(&entry) {
            commands.push(command_value(command));
        }
        return Ok(json!({
            "kind": "command_output",
            "turn": entry.turn,
            "event": entry.id.0,
            "commands": commands,
        }));
    }
    if args.request {
        let attempt = selected_attempt(snapshot, selected)?;
        return Ok(json!({
            "kind": "request",
            "attempt": attempt_value(&attempt),
        }));
    }
    if let Some(entry) = selected {
        let entry = hydrated_entry(snapshot, entry)?;
        return Ok(json!({
            "kind": "turn",
            "turn": turn_value(&entry, true),
        }));
    }
    let mut turns = Vec::new();
    for entry in snapshot.log.active_events() {
        if entry.turn.is_some() {
            turns.push(turn_value(entry, false));
        }
    }
    Ok(json!({"kind": "history", "turns": turns}))
}

fn selected_turn<'a>(
    snapshot: &'a SessionSnapshot,
    args: &SessionShowArgs,
) -> Result<Option<&'a TranscriptEntry>, CliError> {
    if let Some(turn) = args.turn {
        for entry in snapshot.log.active_events() {
            if entry.turn == Some(turn) {
                return Ok(Some(entry));
            }
        }
        return Err(usage_error(format!("turn {turn} does not exist")));
    }
    if args.last {
        let events = snapshot.log.active_events();
        for entry in events.into_iter().rev() {
            if entry.turn.is_some() {
                return Ok(Some(entry));
            }
        }
        return Err(usage_error("session has no numbered turns"));
    }
    Ok(None)
}

fn selected_attempt(
    snapshot: &SessionSnapshot,
    selected: Option<&TranscriptEntry>,
) -> Result<ModelAttempt, CliError> {
    if let Some(entry) = selected {
        let events = snapshot
            .entry_events(entry.id)
            .map_err(session_backend_error)?;
        for event in events.into_iter().rev() {
            if let SessionEvent::ModelAttemptPrepared(attempt) = event {
                return Ok(attempt);
            }
        }
        let turn = entry.turn.unwrap_or_default();
        return Err(usage_error(format!("turn {turn} has no model request")));
    }
    let events = snapshot.log.active_events();
    for entry in events.into_iter().rev() {
        let events = snapshot
            .entry_events(entry.id)
            .map_err(session_backend_error)?;
        for event in events.into_iter().rev() {
            if let SessionEvent::ModelAttemptPrepared(attempt) = event {
                return Ok(attempt);
            }
        }
    }
    Err(usage_error("session has no committed model request"))
}

fn hydrated_entry(
    snapshot: &SessionSnapshot,
    entry: &TranscriptEntry,
) -> Result<TranscriptEntry, CliError> {
    let mut entry = entry.clone();
    entry.agent_events = snapshot
        .entry_events(entry.id)
        .map_err(session_backend_error)?;
    Ok(entry)
}

fn turn_value(entry: &TranscriptEntry, complete: bool) -> Value {
    let mut value = json!({
        "turn": entry.turn,
        "event": entry.id.0,
        "parent_event": event_number(entry.parent),
        "input": session_input_value(&entry.input),
    });
    if complete {
        let mut outputs = Vec::new();
        for output in &entry.output {
            outputs.push(recorded_output_value(output));
        }
        let mut journal = Vec::new();
        for event in &entry.agent_events {
            journal.push(session_event_value(event));
        }
        value["outputs"] = Value::Array(outputs);
        value["journal"] = Value::Array(journal);
    }
    value
}

fn session_input_value(input: &SessionInput) -> Value {
    match input {
        SessionInput::Text(text) => json!({"kind": "text", "text": text}),
        SessionInput::Shell(command) => json!({"kind": "shell", "command": command}),
        SessionInput::Diff => json!({"kind": "diff"}),
        SessionInput::Recovery => json!({"kind": "recovery"}),
    }
}

pub(in crate::cli) fn runtime_output_value(output: &InterpreterEvent) -> Value {
    match output {
        InterpreterEvent::AssistantText(text) => json!({"kind": "assistant_text", "text": text}),
        InterpreterEvent::AssistantDelta(text) => json!({"kind": "assistant_delta", "text": text}),
        InterpreterEvent::ShellCommand(command) => {
            json!({"kind": "shell_command", "command": command})
        }
        InterpreterEvent::CommandOutput(output) => {
            json!({"kind": "command_output", "output": output})
        }
        InterpreterEvent::CommandResult(result) => json!({
            "kind": "command_result",
            "outcome": command_outcome_name(result.outcome),
            "exit_code": result.exit_code,
            "duration_millis": result.duration_millis,
            "captured_lines": result.captured_lines,
            "capture_truncated": result.capture_truncated,
            "excerpt": result.excerpt,
        }),
        InterpreterEvent::Activity(activity) => activity_value("activity", activity),
        InterpreterEvent::ActivityFinished(activity) => {
            activity_value("activity_finished", activity)
        }
        InterpreterEvent::FileEdited(path) => json!({"kind": "file_edited", "path": path}),
        InterpreterEvent::Status(status) => json!({"kind": "status", "message": status}),
        InterpreterEvent::Inspection(inspection) => {
            json!({"kind": "inspection", "inspection": inspection})
        }
        InterpreterEvent::Notice(notice) => json!({"kind": "notice", "message": notice}),
        InterpreterEvent::Error(error) => json!({"kind": "error", "message": error}),
    }
}

fn recorded_output_value(output: &RecordedOutput) -> Value {
    let output = InterpreterEvent::from(output.clone());
    runtime_output_value(&output)
}

fn activity_value(kind: &str, activity: &InterpreterActivity) -> Value {
    let (activity_kind, attempt) = match activity.kind {
        ActivityKind::Thinking { attempt } => ("thinking", Some(attempt)),
        ActivityKind::Running => ("running", None),
    };
    json!({
        "kind": kind,
        "activity": activity_kind,
        "attempt": attempt,
        "elapsed_millis": activity.elapsed_millis,
    })
}

const fn command_outcome_name(outcome: CommandOutcome) -> &'static str {
    match outcome {
        CommandOutcome::Succeeded => "succeeded",
        CommandOutcome::Failed => "failed",
        CommandOutcome::TimedOut => "timed_out",
        CommandOutcome::Signalled => "signalled",
    }
}

fn command_value(command: &crate::semantic::observation::CommandFinished) -> Value {
    json!({
        "command": command.command,
        "outcome": command_outcome_name(
            crate::interpreter::projection::compact_command_result(command).outcome
        ),
        "termination": command.termination,
        "stdout": command.stdout,
        "stdout_truncated": command.stdout_truncated,
        "stderr": command.stderr,
        "stderr_truncated": command.stderr_truncated,
        "duration_millis": command.duration_millis,
    })
}

fn attempt_value(attempt: &ModelAttempt) -> Value {
    let request = &attempt.request;
    json!({
        "id": attempt.id().as_str(),
        "turn": attempt.turn,
        "number": attempt.number,
        "schema_mode": attempt.schema_mode,
        "workspace_revision": attempt.action_domain.workspace_revision(),
        "action_domain": attempt.action_domain,
        "skill_catalog_digest": attempt.skill_catalog_digest,
        "active_skill_digests": attempt.active_skill_digests,
        "request": {
            "provider": request.metadata().provider(),
            "model": request.metadata().model(),
            "options": request.metadata().options(),
            "mode": request.mode(),
            "system_prompt": request.prompt().system_prompt(),
            "conversation": request.prompt().conversation(),
            "tools": request.prompt().tools(),
            "payload": request.payload(),
            "payload_hash": request.payload_hash(),
        },
    })
}

fn session_event_value(event: &SessionEvent) -> Value {
    match event {
        SessionEvent::ModelAttemptPrepared(attempt) => {
            json!({"kind": "model_attempt_prepared", "attempt": attempt_value(attempt)})
        }
        SessionEvent::ModelOutputReceived(output) => {
            json!({"kind": "model_output_received", "output": output})
        }
        SessionEvent::ModelAttemptFailed(failure) => {
            json!({"kind": "model_attempt_failed", "failure": failure})
        }
        SessionEvent::ModelResponded(response) => {
            json!({"kind": "model_responded", "response": response})
        }
        SessionEvent::ActionExecuted(execution) => {
            json!({"kind": "action_executed", "execution": execution})
        }
        SessionEvent::EffectRecorded(effect) => {
            json!({"kind": "effect_recorded", "effect": effect})
        }
        SessionEvent::ContextTransformed(transform) => {
            json!({"kind": "context_transformed", "transform": transform})
        }
        SessionEvent::MessageAppended(message) => {
            json!({"kind": "message_appended", "message": message})
        }
        SessionEvent::KnowledgeObserved(observation) => {
            json!({"kind": "knowledge_observed", "observation": observation})
        }
        SessionEvent::UserActionRecorded(action) => {
            json!({"kind": "user_action_recorded", "action": action})
        }
        SessionEvent::TurnStarted(turn) => json!({"kind": "turn_started", "turn": turn}),
        SessionEvent::StateChanged(state) => json!({"kind": "state_changed", "state": state}),
        SessionEvent::SkillCatalogObserved(catalog) => {
            json!({"kind": "skill_catalog_observed", "catalog": catalog})
        }
        SessionEvent::SkillActivated(activation) => {
            json!({"kind": "skill_activated", "activation": activation})
        }
        SessionEvent::SkillResourceRead(resource) => {
            json!({"kind": "skill_resource_read", "resource": resource})
        }
    }
}

fn events_view(
    snapshot: &SessionSnapshot,
    after: Option<u64>,
    limit: Option<NonZeroUsize>,
) -> Result<Value, CliError> {
    let after = after.unwrap_or_default();
    let mut events = Vec::new();
    for entry in snapshot.log.active_events() {
        if entry.id.0 <= after {
            continue;
        }
        if let Some(limit) = limit
            && events.len() == limit.get()
        {
            break;
        }
        let mut outputs = Vec::new();
        for output in &entry.output {
            outputs.push(recorded_output_value(output));
        }
        let agent_events = snapshot
            .entry_events(entry.id)
            .map_err(session_backend_error)?;
        let mut journal = Vec::new();
        for event in &agent_events {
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
    let next_after = events
        .last()
        .and_then(|event| event.get("event"))
        .and_then(Value::as_u64)
        .unwrap_or(after);
    let mut checkpoints = Vec::new();
    for checkpoint in &snapshot.checkpoints {
        checkpoints.push(session_event_value(checkpoint));
    }
    Ok(json!({
        "kind": "events",
        "events": events,
        "checkpoints": checkpoints,
        "next_after": next_after,
    }))
}

fn event_number(event: Option<crate::session::transcript::TranscriptEventId>) -> Option<u64> {
    event.map(|event| event.0)
}

fn render_inspection_human(
    snapshot: &SessionSnapshot,
    args: &SessionShowArgs,
) -> Result<(), CliError> {
    if args.events {
        return render_events_human(snapshot, args.after, args.limit);
    }
    let selected = selected_turn(snapshot, args)?;
    if args.output {
        let Some(entry) = selected else {
            return Err(usage_error("--output requires a selected turn"));
        };
        let entry = hydrated_entry(snapshot, entry)?;
        return render_commands_human(&entry);
    }
    if args.request {
        let attempt = selected_attempt(snapshot, selected)?;
        let inspection = InterpreterInspection::Request(Box::new(attempt));
        let rendered = crate::ui::line::inspection::render_inspection(&inspection);
        println!("{rendered}");
        return Ok(());
    }
    if let Some(entry) = selected {
        println!(
            "{} │ {}",
            entry.turn.unwrap_or_default(),
            entry.input.display()
        );
        for output in &entry.output {
            render_recorded_output(output);
        }
        return Ok(());
    }
    let summary = &snapshot.summary;
    let name = summary.name.as_deref().unwrap_or("(unnamed)");
    println!("session  {}  {name}", summary.id);
    println!("updated  {}", format_session_age(summary.updated_at_millis));
    println!("state    {}", snapshot_state(summary.checkpoint_count));
    match summary.last_event {
        Some(event) => println!("head     event {event}"),
        None => println!("head     none"),
    }
    println!();
    let mut found = false;
    for entry in snapshot.log.active_events() {
        let Some(turn) = entry.turn else {
            continue;
        };
        found = true;
        println!("{turn}  {}", entry.input.display());
    }
    if !found {
        println!("no submitted turns");
    }
    Ok(())
}

fn render_events_human(
    snapshot: &SessionSnapshot,
    after: Option<u64>,
    limit: Option<NonZeroUsize>,
) -> Result<(), CliError> {
    let after = after.unwrap_or_default();
    let mut count = 0_usize;
    for entry in snapshot.log.active_events() {
        if entry.id.0 <= after {
            continue;
        }
        if let Some(limit) = limit
            && count == limit.get()
        {
            break;
        }
        let _agent_events = snapshot
            .entry_events(entry.id)
            .map_err(session_backend_error)?;
        match entry.turn {
            Some(turn) => println!(
                "event {}  turn {turn}  {}",
                entry.id.0,
                entry.input.display()
            ),
            None => println!("event {}  {}", entry.id.0, entry.input.display()),
        }
        count = count.saturating_add(1);
    }
    for checkpoint in &snapshot.checkpoints {
        println!("checkpoint  {}", session_event_kind(checkpoint));
    }
    Ok(())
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
        SessionEvent::TurnStarted(_turn) => "turn_started",
        SessionEvent::StateChanged(_state) => "state_changed",
        SessionEvent::SkillCatalogObserved(_catalog) => "skill_catalog_observed",
        SessionEvent::SkillActivated(_activation) => "skill_activated",
        SessionEvent::SkillResourceRead(_resource) => "skill_resource_read",
    }
}

fn render_recorded_output(output: &RecordedOutput) {
    match output {
        RecordedOutput::AssistantText(text)
        | RecordedOutput::AssistantDelta(text)
        | RecordedOutput::CommandOutput(text)
        | RecordedOutput::Status(text)
        | RecordedOutput::Notice(text) => println!("{text}"),
        RecordedOutput::ShellCommand(command) => println!("$ {command}"),
        RecordedOutput::CommandResult(result) => println!("{}", result.rendered()),
        RecordedOutput::FileEdited(path) => println!("> edited {}", path.display()),
        RecordedOutput::Error(error) => println!("error: {error}"),
    }
}

fn render_commands_human(entry: &TranscriptEntry) -> Result<(), CliError> {
    let commands = session_command_observations(entry);
    if commands.is_empty() {
        println!(
            "turn {} has no captured command output",
            entry.turn.unwrap_or_default()
        );
        return Ok(());
    }
    for (index, command) in commands.iter().enumerate() {
        if index != 0 {
            println!();
        }
        println!("$ {}", command.command);
        println!(
            "{}",
            crate::ui::line::inspection::render_command_status(command)
        );
        println!("\nstdout:\n{}", empty_marker(&command.stdout));
        if command.stdout_truncated {
            println!("[stdout capture truncated]");
        }
        println!("\nstderr:\n{}", empty_marker(&command.stderr));
        if command.stderr_truncated {
            println!("[stderr capture truncated]");
        }
    }
    Ok(())
}
