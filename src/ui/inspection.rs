//! Renders inspection payloads and durable output as plain text.
//!
//! The REPL, the pager, and `ansi sessions show` all print history through
//! this module so the wording of a replayed turn never diverges from the
//! wording the user saw live.

use std::path::Path;

use crate::interpreter::{
    CommandFinished, CommandOutputInspection, ContextPreview, InterpreterInspection,
    InterpreterSessionSummary, RecordedOutput, RequestInspection, SkillInspection, TurnInspection,
    TurnSummary, compact_command_result,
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

fn render_context(context: &ContextPreview) -> String {
    format!(
        "next model request prefix (before the next user input)\n\nestimated input tokens: ~{}\n\nsystem prompt:\n{}\n\nmessages:\n{}\n\ntool definitions:\n{}",
        context.estimated_input_tokens,
        context.system_prompt,
        pretty_json(&context.messages),
        pretty_json(&context.tools),
    )
}

/// Renders the skills as aligned columns: name, where it comes from, and
/// what it is for. The file path is the model's business, not the reader's,
/// so it stays out.
fn render_skills(skills: &SkillInspection) -> String {
    let mut rendered = String::new();
    if skills.available.is_empty() {
        rendered.push_str("no skills\n");
    }
    let mut name_width = 0;
    let mut scope_width = 0;
    for skill in &skills.available {
        name_width = name_width.max(skill.name.chars().count());
        scope_width = scope_width.max(skill.scope.chars().count());
    }
    for skill in &skills.available {
        rendered.push_str(&format!(
            "{:<name_width$}  {:<scope_width$}  {}\n",
            skill.name,
            skill.scope,
            skill.description.trim()
        ));
    }
    if !skills.diagnostics.is_empty() {
        if !skills.available.is_empty() {
            rendered.push('\n');
        }
        for diagnostic in &skills.diagnostics {
            rendered.push_str(&format!("! {diagnostic}\n"));
        }
    }
    rendered.trim_end().to_owned()
}

/// Renders one dispatched request; the tool definitions appear only inside
/// the exact payload, which already carries them verbatim.
fn render_request(request: &RequestInspection) -> String {
    format!(
        "model request\n\nturn: {}\nrequest: {}\nprovider: {}\nmodel: {}\npayload address: {}\n\nsystem prompt:\n{}\n\nmessages:\n{}\n\nexact provider payload:\n{}",
        request.turn,
        request.index,
        request.provider,
        request.model,
        request.payload_address,
        request.system_prompt,
        pretty_json(&request.messages),
        pretty_json(&request.payload),
    )
}

fn render_request_diff(before: &RequestInspection, after: &RequestInspection) -> String {
    let mut rendered = format!(
        "model request diff: turn {} -> turn {}\n\n{}\n{}\n",
        before.turn,
        after.turn,
        request_component_change("system prompt", &before.system_prompt, &after.system_prompt),
        request_component_change(
            "conversation",
            &pretty_json(&before.messages),
            &pretty_json(&after.messages),
        ),
    );
    rendered.push_str(&request_component_change(
        "tool definitions",
        &pretty_json(&before.tools),
        &pretty_json(&after.tools),
    ));
    rendered.push('\n');
    rendered.push_str(&request_component_change(
        "provider payload",
        &pretty_json(&before.payload),
        &pretty_json(&after.payload),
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
