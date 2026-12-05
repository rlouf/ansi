//! Renders inspection payloads and durable output as plain text.
//!
//! The REPL, the pager, and `ansi show` all print history through
//! this module so the wording of a replayed turn never diverges from the
//! wording the user saw live.

use std::fmt::Write as _;
use std::path::Path;

use ansi_interpreter::{
    ActiveModelStatus, CommandFinished, CommandOutputInspection, CostInspection, DiffInspection,
    InterpreterInspection, ModelSwitchedInspection, ModelsInspection, RecordedOutput,
    RequestInspection, SkillInspection, TurnInspection, TurnSummary, compact_command_result,
};

/// Renders one inspection payload as the text shown in a terminal.
///
/// # Examples
///
/// ```
/// use ansi_interpreter::InterpreterInspection;
/// use ansi_ui::render_inspection;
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
        InterpreterInspection::Skills(skills) => render_skills(skills),
        InterpreterInspection::Request(request) => render_request(request),
        InterpreterInspection::Models(models) => render_models(models),
        InterpreterInspection::ModelSwitched(switched) => render_model_switched(switched),
        InterpreterInspection::Diff(diff) => render_diff(diff),
        InterpreterInspection::Cost(cost) => render_cost(cost),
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

fn pretty_json(value: &(impl serde::Serialize + ?Sized)) -> String {
    match serde_json::to_string_pretty(value) {
        Ok(value) => value,
        Err(error) => format!("<could not render JSON: {error}>"),
    }
}

fn render_models(models: &ModelsInspection) -> String {
    let mut out = String::new();
    match &models.active {
        ActiveModelStatus::Selected {
            profile: Some(name),
            model,
            api,
        } => {
            let _ = writeln!(out, "active model: {name} ({model}, {api})");
        }
        ActiveModelStatus::Selected {
            profile: None,
            model,
            api,
        } => {
            let _ = writeln!(out, "active model: {model} ({api})");
        }
        ActiveModelStatus::Unavailable { reason } => {
            let _ = writeln!(out, "active model: unavailable ({reason})");
        }
    }
    if let Some(error) = &models.list_error {
        let _ = write!(out, "cannot list model profiles: {error}");
    } else if models.profiles.is_empty() {
        out.push_str(
            "no model profiles configured (set ANTHROPIC_API_KEY / OPENAI_API_KEY or add [[models]] to ~/.ansi/models.toml)",
        );
    } else {
        out.push_str("available profiles:\n");
        for entry in &models.profiles {
            let default_tag = if entry.default { ", default" } else { "" };
            let auth_tag = if entry.auth_ready {
                ""
            } else {
                ", missing auth"
            };
            let active_tag = if entry.active { " *" } else { "" };
            let _ = writeln!(
                out,
                "  {}{active_tag}: {} ({}) [{}{default_tag}{auth_tag}]",
                entry.name, entry.model, entry.api, entry.source
            );
        }
        out.push_str("use /model PROFILE to switch");
    }
    out.trim_end().to_owned()
}

fn render_model_switched(switched: &ModelSwitchedInspection) -> String {
    format!(
        "switched model to {} ({}, {})",
        switched.profile, switched.model, switched.api
    )
}

fn render_diff(diff: &DiffInspection) -> String {
    if diff.is_clean() {
        return "working tree is clean".to_owned();
    }
    let mut sections = Vec::new();
    if !diff.status.is_empty() {
        sections.push(format!("status:\n{}", diff.status));
    }
    if !diff.stat.is_empty() {
        sections.push(format!("diffstat:\n{}", diff.stat));
    }
    if !diff.patch.is_empty() {
        if diff.truncated_lines > 0 {
            sections.push(format!(
                "{}\n… ({} more lines; run `git diff` for full output)",
                diff.patch, diff.truncated_lines
            ));
        } else {
            sections.push(diff.patch.clone());
        }
    }
    sections.join("\n\n")
}

fn render_cost(cost: &CostInspection) -> String {
    let model_label = cost.model.as_deref().unwrap_or("unconfigured");
    let mut out = format!(
        "session: {} · model: {model_label}\nturns: {} · model calls: {}",
        cost.session, cost.turns, cost.model_calls,
    );
    if cost.usage_attempts > 0 {
        let _ = write!(
            out,
            "\ntokens: {} input · {} output · {} total",
            format_count(cost.input_tokens),
            format_count(cost.output_tokens),
            format_count(cost.total_tokens),
        );
        if cost.cache_read_tokens > 0 || cost.cache_creation_tokens > 0 {
            let _ = write!(
                out,
                " (cache read: {}, cache write: {})",
                format_count(cost.cache_read_tokens),
                format_count(cost.cache_creation_tokens),
            );
        }
    } else {
        out.push_str("\ntokens: no provider usage telemetry recorded yet");
    }
    out
}

fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

#[cfg(test)]
mod tests {
    use ansi_interpreter::{ActionSummary, InterpreterInspection, RecordedOutput, TurnInspection};

    use super::render_inspection;

    #[test]
    fn replayed_turn_joins_streamed_deltas() {
        let turn = TurnInspection {
            turn: 1,
            input: "Inspect".into(),
            output: vec![
                RecordedOutput::ActionStarted(ActionSummary::Read {
                    path: "README.md".into(),
                }),
                RecordedOutput::AssistantDelta("The workspace has ".into()),
                RecordedOutput::AssistantDelta("main.rs and README.md.\n".into()),
                RecordedOutput::AssistantDelta("Done.".into()),
                RecordedOutput::Status("✓ 1 step".into()),
            ],
        };

        let rendered = render_inspection(&InterpreterInspection::Turn(Box::new(turn)));

        assert_eq!(
            rendered,
            "1 │ Inspect\nreading README.md\nThe workspace has main.rs and README.md.\nDone.\n✓ 1 step"
        );
    }

    #[test]
    fn renders_models_switched_diff_and_cost_inspections() {
        use ansi_interpreter::{
            ActiveModelStatus, CostInspection, DiffInspection, ModelProfileEntry,
            ModelSwitchedInspection, ModelsInspection,
        };

        let models =
            render_inspection(&InterpreterInspection::Models(Box::new(ModelsInspection {
                active: ActiveModelStatus::Selected {
                    profile: Some("fast".into()),
                    model: "gpt-5".into(),
                    api: "codex-responses".into(),
                },
                profiles: vec![ModelProfileEntry {
                    name: "fast".into(),
                    model: "gpt-5".into(),
                    api: "codex-responses".into(),
                    source: "project".into(),
                    default: true,
                    auth_ready: true,
                    active: true,
                }],
                list_error: None,
            })));
        assert!(models.contains("active model: fast (gpt-5, codex-responses)"));
        assert!(models.contains("fast *: gpt-5 (codex-responses) [project, default]"));

        let switched = render_inspection(&InterpreterInspection::ModelSwitched(Box::new(
            ModelSwitchedInspection {
                profile: "fast".into(),
                model: "gpt-5".into(),
                api: "codex-responses".into(),
            },
        )));
        assert_eq!(switched, "switched model to fast (gpt-5, codex-responses)");

        let clean = render_inspection(&InterpreterInspection::Diff(Box::new(DiffInspection {
            status: String::new(),
            stat: String::new(),
            patch: String::new(),
            truncated_lines: 0,
        })));
        assert_eq!(clean, "working tree is clean");

        let cost = render_inspection(&InterpreterInspection::Cost(Box::new(CostInspection {
            session: "demo".into(),
            model: Some("gpt-5".into()),
            turns: 2,
            model_calls: 3,
            usage_attempts: 3,
            input_tokens: 1_250,
            output_tokens: 400,
            total_tokens: 1_650,
            cache_read_tokens: 500,
            cache_creation_tokens: 0,
        })));
        assert!(cost.contains("turns: 2 · model calls: 3"));
        assert!(
            cost.contains(
                "1,250 input · 400 output · 1,650 total (cache read: 500, cache write: 0)"
            )
        );
    }
}
