use crate::interpreter::{
    CommandOutputInspection, InterpreterInspection, InterpreterSessionSummary, SkillInspection,
    TurnInspection, TurnSummary,
};
use crate::runtime::agent::PromptPreview;
use crate::runtime::trajectory::ModelAttempt;
use crate::session::output::RecordedOutput;
use crate::skill::{SkillDiagnosticSeverity, SkillScope};

pub(crate) fn render_inspection(inspection: &InterpreterInspection) -> String {
    match inspection {
        InterpreterInspection::History(turns) => render_history(turns),
        InterpreterInspection::Turn(turn) => render_turn(turn),
        InterpreterInspection::CommandOutput(output) => render_command_output(output),
        InterpreterInspection::Context(context) => render_context(context),
        InterpreterInspection::Skills(skills) => render_skills(skills),
        InterpreterInspection::Request(request) => render_request(request),
        InterpreterInspection::RequestDiff { before, after } => render_request_diff(before, after),
        InterpreterInspection::Sessions(sessions) => render_sessions(sessions),
    }
}

fn render_history(turns: &[TurnSummary]) -> String {
    if turns.is_empty() {
        return "no submitted turns".to_owned();
    }
    let mut rendered = String::new();
    for turn in turns {
        rendered.push_str(&format!("{}  {}\n", turn.turn, turn.input));
    }
    rendered.trim_end().to_owned()
}

fn render_turn(turn: &TurnInspection) -> String {
    let mut rendered = format!("{} │ {}", turn.turn, turn.input);
    for output in &turn.output {
        rendered.push('\n');
        rendered.push_str(&render_recorded_output(output));
    }
    rendered
}

fn render_recorded_output(output: &RecordedOutput) -> String {
    match output {
        RecordedOutput::AssistantText(text) | RecordedOutput::AssistantDelta(text) => text.clone(),
        RecordedOutput::ShellCommand(command) => format!("$ {command}"),
        RecordedOutput::CommandOutput(output) => output.clone(),
        RecordedOutput::CommandResult(result) => result.rendered(),
        RecordedOutput::FileEdited(path) => format!("> edited {}", path.display()),
        RecordedOutput::Status(status) | RecordedOutput::Notice(status) => status.clone(),
        RecordedOutput::Error(error) => format!("error: {error}"),
    }
}

fn render_command_output(output: &CommandOutputInspection) -> String {
    if output.commands.is_empty() {
        return format!("turn {} has no captured command output", output.turn);
    }
    let mut rendered = String::new();
    for (index, command) in output.commands.iter().enumerate() {
        if index != 0 {
            rendered.push_str("\n\n");
        }
        rendered.push_str(&format!("$ {}\n", command.command));
        rendered.push_str(&render_command_status(command));
        rendered.push_str("\n\nstdout:\n");
        if command.stdout.is_empty() {
            rendered.push_str("<empty>");
        } else {
            rendered.push_str(command.stdout.trim_end());
        }
        if command.stdout_truncated {
            rendered.push_str("\n[stdout capture truncated]");
        }
        rendered.push_str("\n\nstderr:\n");
        if command.stderr.is_empty() {
            rendered.push_str("<empty>");
        } else {
            rendered.push_str(command.stderr.trim_end());
        }
        if command.stderr_truncated {
            rendered.push_str("\n[stderr capture truncated]");
        }
    }
    rendered
}

fn render_context(context: &PromptPreview) -> String {
    let prompt = context.prompt();
    let messages = pretty_json(prompt.conversation().messages());
    let tools = pretty_json(prompt.tools());
    format!(
        "next model request prefix (before the next user input)\n\nschema mode: {:?}\nestimated input tokens: ~{}\n\nsystem prompt:\n{}\n\nmessages:\n{}\n\ntool definitions:\n{}\n\naction domain:\n{:#?}",
        context.schema_mode(),
        context.estimated_input_tokens(),
        prompt.system_prompt(),
        messages,
        tools,
        context.action_domain(),
    )
}

fn render_skills(skills: &SkillInspection) -> String {
    let catalog = &skills.catalog;
    let mut rendered = String::new();
    rendered.push_str("Available skills:\n");
    if catalog.effective.is_empty() {
        rendered.push_str("  (none)\n");
    }
    for manifest in &catalog.effective {
        let scope = match manifest.scope {
            SkillScope::Explicit => "explicit",
            SkillScope::Project => "project",
            SkillScope::Global => "global",
        };
        rendered.push_str(&format!(
            "  ${} [{scope}] {}\n    {}\n",
            manifest.name,
            manifest.description,
            manifest.discovered_path.display()
        ));
    }
    rendered.push_str("Active skills:\n");
    if skills.active.is_empty() {
        rendered.push_str("  (none)\n");
    }
    for manifest in &skills.active {
        rendered.push_str(&format!(
            "  {} {}\n",
            manifest.name,
            manifest.digest.as_str()
        ));
    }
    if !catalog.shadowed.is_empty() {
        rendered.push_str("Shadowed skills:\n");
        for shadowed in &catalog.shadowed {
            rendered.push_str(&format!(
                "  {}: {} shadows {}\n",
                shadowed.name,
                shadowed.selected.display(),
                shadowed.shadowed.display()
            ));
        }
    }
    if !catalog.diagnostics.is_empty() {
        rendered.push_str("Diagnostics:\n");
        for diagnostic in &catalog.diagnostics {
            let severity = match diagnostic.severity {
                SkillDiagnosticSeverity::Warning => "warning",
                SkillDiagnosticSeverity::Error => "error",
            };
            rendered.push_str(&format!(
                "  {severity} [{}] {}",
                diagnostic.code, diagnostic.message
            ));
            if let Some(path) = &diagnostic.path {
                rendered.push_str(&format!(" ({})", path.display()));
            }
            rendered.push('\n');
        }
    }
    rendered
}

fn render_request(attempt: &ModelAttempt) -> String {
    let messages = pretty_json(attempt.request.prompt().conversation().messages());
    let tools = pretty_json(attempt.request.prompt().tools());
    let options = pretty_json(attempt.request.metadata().options());
    let payload = pretty_json(attempt.request.payload());
    format!(
        "model request\n\nattempt: {}\nturn: {}\nnumber: {}\nprovider: {}\nmodel: {}\nmode: {:?}\nschema mode: {:?}\npayload hash: {}\n\nsystem prompt:\n{}\n\nmessages:\n{}\n\ntool definitions:\n{}\n\nprovider options:\n{}\n\nexact provider payload:\n{}\n\naction domain:\n{:#?}",
        attempt.id().as_str(),
        attempt.turn,
        attempt.number,
        attempt.request.metadata().provider(),
        attempt.request.metadata().model(),
        attempt.request.mode(),
        attempt.schema_mode,
        attempt.request.payload_hash(),
        attempt.request.prompt().system_prompt(),
        messages,
        tools,
        options,
        payload,
        attempt.action_domain,
    )
}

fn render_request_diff(before: &ModelAttempt, after: &ModelAttempt) -> String {
    let mut rendered = format!(
        "model request diff: turn {} -> turn {}\n\n{}\n{}\n",
        before.turn,
        after.turn,
        request_component_change(
            "system prompt",
            before.request.prompt().system_prompt(),
            after.request.prompt().system_prompt(),
        ),
        request_component_change(
            "conversation",
            &pretty_json(before.request.prompt().conversation()),
            &pretty_json(after.request.prompt().conversation()),
        ),
    );
    rendered.push_str(&request_component_change(
        "tool definitions",
        &pretty_json(before.request.prompt().tools()),
        &pretty_json(after.request.prompt().tools()),
    ));
    rendered.push('\n');
    rendered.push_str(&request_component_change(
        "provider options",
        &pretty_json(before.request.metadata().options()),
        &pretty_json(after.request.metadata().options()),
    ));
    rendered.push('\n');
    rendered.push_str(&request_component_change(
        "provider payload",
        &pretty_json(before.request.payload()),
        &pretty_json(after.request.payload()),
    ));
    rendered
}

fn request_component_change(name: &str, before: &str, after: &str) -> String {
    if before == after {
        return format!("{name}: unchanged");
    }
    format!("{name}: changed\n\n--- before\n{before}\n\n+++ after\n{after}")
}

fn render_sessions(sessions: &[InterpreterSessionSummary]) -> String {
    let mut rendered = String::new();
    for session in sessions {
        let mut line = match &session.name {
            Some(name) => format!("{name} ({})", short_session_id(&session.id)),
            None => session.id.clone(),
        };
        if session.current {
            line.push_str(" (current)");
        }
        if let Some(preview) = &session.preview {
            line.push_str(" — ");
            line.push_str(preview);
        }
        rendered.push_str(&line);
        rendered.push('\n');
    }
    rendered.trim_end().to_owned()
}

fn short_session_id(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn pretty_json(value: &(impl serde::Serialize + ?Sized)) -> String {
    match serde_json::to_string_pretty(value) {
        Ok(value) => value,
        Err(error) => format!("<could not render JSON: {error}>"),
    }
}

pub(crate) fn render_command_status(
    command: &crate::semantic::observation::CommandFinished,
) -> String {
    crate::interpreter::projection::compact_command_result(command).summary()
}
