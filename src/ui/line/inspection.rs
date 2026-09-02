//! Renders inspection payloads and durable output as plain text.
//!
//! The REPL, the pager, and `ansi sessions show` all print history through
//! this module so the wording of a replayed turn never diverges from the
//! wording the user saw live.

use std::path::Path;

use crate::interpreter::{
    CommandFinished, CommandOutputInspection, InterpreterInspection, InterpreterSessionSummary,
    ModelAttempt, PromptPreview, RecordedOutput, SkillDiagnosticSeverity, SkillInspection,
    SkillScope, TurnInspection, TurnSummary, compact_command_result,
};

/// Renders one inspection payload as the text shown in a terminal.
///
/// # Examples
///
/// ```
/// use ansi::interpreter::InterpreterInspection;
/// use ansi::ui::line::render_inspection;
///
/// let rendered = render_inspection(&InterpreterInspection::History(Vec::new()));
/// assert_eq!(rendered, "no submitted turns");
/// ```
#[must_use]
pub fn render_inspection(inspection: &InterpreterInspection) -> String {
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

pub(super) fn shell_command_line(command: &str) -> String {
    format!("$ {command}")
}

pub(super) fn file_edited_line(path: &Path) -> String {
    format!("> edited {}", path.display())
}

pub(super) fn error_line(error: &str) -> String {
    format!("error: {error}")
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

/// Renders one replayed turn, joining streamed deltas back into the message
/// the user saw live.
fn render_turn(turn: &TurnInspection) -> String {
    let mut rendered = format!("{} │ {}", turn.turn, turn.input);
    let mut streaming = false;
    for output in &turn.output {
        match output {
            RecordedOutput::AssistantDelta(text) => {
                if !streaming {
                    rendered.push('\n');
                    streaming = true;
                }
                rendered.push_str(text);
            }
            RecordedOutput::AssistantText(_)
            | RecordedOutput::ShellCommand(_)
            | RecordedOutput::ActionStarted(_)
            | RecordedOutput::CommandResult(_)
            | RecordedOutput::FileEdited(_)
            | RecordedOutput::Status(_)
            | RecordedOutput::Notice(_)
            | RecordedOutput::Error(_) => {
                streaming = false;
                if !rendered.ends_with('\n') {
                    rendered.push('\n');
                }
                rendered.push_str(&render_recorded_output(output));
            }
        }
    }
    rendered
}

fn render_recorded_output(output: &RecordedOutput) -> String {
    match output {
        RecordedOutput::AssistantText(text) | RecordedOutput::AssistantDelta(text) => text.clone(),
        RecordedOutput::ShellCommand(command) => shell_command_line(command),
        RecordedOutput::ActionStarted(summary) => summary.started(),
        RecordedOutput::CommandResult(result) => result.rendered(),
        RecordedOutput::FileEdited(path) => file_edited_line(path),
        RecordedOutput::Status(status) | RecordedOutput::Notice(status) => status.clone(),
        RecordedOutput::Error(error) => error_line(error),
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
        rendered.push_str(&shell_command_line(&command.command));
        rendered.push('\n');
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

fn render_command_status(command: &CommandFinished) -> String {
    compact_command_result(command).summary()
}

fn render_context(context: &PromptPreview) -> String {
    let prompt = context.prompt();
    let messages = pretty_json(prompt.conversation().messages());
    let tools = pretty_json(prompt.tools());
    let domain = pretty_json(context.action_domain());
    format!(
        "next model request prefix (before the next user input)\n\nschema mode: {:?}\nestimated input tokens: ~{}\n\nsystem prompt:\n{}\n\nmessages:\n{}\n\ntool definitions:\n{}\n\naction domain:\n{}",
        context.schema_mode(),
        context.estimated_input_tokens(),
        prompt.system_prompt(),
        messages,
        tools,
        domain,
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

/// Renders one dispatched request; the tool definitions appear only inside
/// the exact payload, which already carries them verbatim.
fn render_request(attempt: &ModelAttempt) -> String {
    let messages = pretty_json(attempt.request.prompt().conversation().messages());
    let options = pretty_json(attempt.request.metadata().options());
    let payload = pretty_json(attempt.request.payload());
    let domain = pretty_json(&attempt.action_domain);
    format!(
        "model request\n\nattempt: {}\nstep: {}\nnumber: {}\nprovider: {}\nmodel: {}\nmode: {:?}\nschema mode: {:?}\npayload hash: {}\n\nsystem prompt:\n{}\n\nmessages:\n{}\n\nprovider options:\n{}\n\nexact provider payload:\n{}\n\naction domain:\n{}",
        attempt.id().as_str(),
        attempt.step,
        attempt.number,
        attempt.request.metadata().provider(),
        attempt.request.metadata().model(),
        attempt.request.mode(),
        attempt.schema_mode,
        attempt.request.payload_hash(),
        attempt.request.prompt().system_prompt(),
        messages,
        options,
        payload,
        domain,
    )
}

fn render_request_diff(before: &ModelAttempt, after: &ModelAttempt) -> String {
    let mut rendered = format!(
        "model request diff: step {} -> step {}\n\n{}\n{}\n",
        before.step,
        after.step,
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
