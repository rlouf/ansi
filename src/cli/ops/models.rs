//! Model profile inspection and live endpoint diagnostics: `ansi models` and
//! `ansi models doctor`.

use std::fmt::Write as _;
use std::io::{self, Write as _};

use serde_json::json;

use crate::cli::args::SharedArgs;
use crate::cli::{CliError, block_on, io_error, session_backend_error};
use ansi_frontend::model::{
    ModelDoctorResult, ModelProfileSummary, doctor_models, list_profiles, missing_model_hint,
};

use super::{ModelsArgs, ModelsCommand, ModelsDoctorArgs};

pub(in crate::cli) fn run_models(args: ModelsArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if let Some(ModelsCommand::Doctor(doctor)) = args.command {
        return run_models_doctor(doctor, args.json, shared);
    }
    run_models_list(args.json, shared)
}

fn run_models_list(json_output: bool, shared: SharedArgs) -> Result<u8, CliError> {
    let workspace = shared.workspace()?;
    let profiles = list_profiles(&workspace).map_err(session_backend_error)?;
    let mut stdout = io::stdout().lock();
    if json_output {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string(&profiles).map_err(io_error)?
        )?;
        return Ok(0);
    }
    if profiles.is_empty() {
        writeln!(stdout, "{}", missing_model_hint(&workspace))?;
        return Ok(0);
    }
    write!(stdout, "{}", format_model_list(&profiles))?;
    Ok(0)
}

fn run_models_doctor(
    args: ModelsDoctorArgs,
    parent_json: bool,
    shared: SharedArgs,
) -> Result<u8, CliError> {
    let json_output = parent_json || args.json;
    let workspace = shared.workspace()?;
    let requested = args.profile.as_deref();
    let results = block_on(async {
        doctor_models(&workspace, requested)
            .await
            .map_err(session_backend_error)
    })?;

    let mut stdout = io::stdout().lock();
    if results.is_empty() {
        let hint = missing_model_hint(&workspace);
        if json_output {
            let doc = json!({
                "ok": false,
                "profiles": [],
                "error": hint,
            });
            writeln!(stdout, "{}", serde_json::to_string(&doc).map_err(io_error)?)?;
        } else {
            writeln!(stdout, "[error] models: {hint}")?;
        }
        return Ok(1);
    }

    let all_ok = results.iter().all(|entry| entry.ok);
    if json_output {
        let doc = json!({
            "ok": all_ok,
            "profiles": results,
        });
        writeln!(stdout, "{}", serde_json::to_string(&doc).map_err(io_error)?)?;
    } else {
        let styled = crate::ui::OutputStyle::detect(&io::stdout()) == crate::ui::OutputStyle::Ansi;
        write!(stdout, "{}", format_model_doctor_styled(&results, styled))?;
    }
    Ok(u8::from(!all_ok))
}

fn format_model_list(profiles: &[ModelProfileSummary]) -> String {
    let model_labels: Vec<String> = profiles
        .iter()
        .map(|entry| match &entry.thinking {
            Some(thinking) => format!("{} (thinking={thinking})", entry.model),
            None => entry.model.clone(),
        })
        .collect();
    let name_width = profiles
        .iter()
        .map(|entry| entry.name.len())
        .max()
        .unwrap_or(0);
    let model_width = model_labels.iter().map(String::len).max().unwrap_or(0);
    let api_width = profiles
        .iter()
        .map(|entry| entry.api.as_str().len())
        .max()
        .unwrap_or(0);
    let source_width = profiles
        .iter()
        .map(|entry| entry.source.len())
        .max()
        .unwrap_or(0);

    let mut out = String::new();
    for (entry, model_label) in profiles.iter().zip(&model_labels) {
        let marker = if entry.default { '*' } else { ' ' };
        let auth = if entry.auth.ready {
            format!("ready ({})", entry.auth.detail)
        } else {
            format!("missing ({})", entry.auth.detail)
        };
        let _ = writeln!(
            out,
            "{marker} {:<name_width$}  {:<model_width$}  {:<api_width$}  {:<source_width$}  {auth}",
            entry.name, model_label, entry.api, entry.source
        );
    }
    out
}

#[cfg(test)]
fn format_model_doctor(results: &[ModelDoctorResult]) -> String {
    format_model_doctor_styled(results, false)
}

fn format_model_doctor_styled(results: &[ModelDoctorResult], styled: bool) -> String {
    let mut out = String::new();
    for entry in results {
        let badge = match (entry.ok, styled) {
            (true, true) => "\x1b[32m[ok]\x1b[0m",
            (false, true) => "\x1b[31m[error]\x1b[0m",
            (true, false) => "[ok]",
            (false, false) => "[error]",
        };
        let marker = if entry.default { "* " } else { "" };
        let timing = match (entry.ok, entry.latency_ms) {
            (true, Some(ms)) => format!(" ({ms}ms)"),
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "{badge} {marker}{} ({}, {}, {}): {}{timing}",
            entry.name, entry.model, entry.api, entry.source, entry.detail
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use ansi_frontend::model::{ModelApi, ModelAuthStatus, ModelDoctorResult, ModelProfileSummary};

    use super::{format_model_doctor, format_model_list};

    #[test]
    fn format_model_list_aligns_columns_and_marks_default_and_auth() {
        let rendered = format_model_list(&[
            ModelProfileSummary {
                name: "claude".to_owned(),
                model: "claude-sonnet-4-6".to_owned(),
                api: ModelApi::AnthropicMessages,
                url: "https://api.anthropic.com/v1/messages".to_owned(),
                thinking: Some("high".to_owned()),
                default: true,
                source: "ansi.toml",
                auth: ModelAuthStatus {
                    ready: true,
                    detail: "env ANTHROPIC_API_KEY".to_owned(),
                },
            },
            ModelProfileSummary {
                name: "codex".to_owned(),
                model: "gpt-5.3-codex".to_owned(),
                api: ModelApi::CodexResponses,
                url: "https://chatgpt.com/backend-api/codex/responses".to_owned(),
                thinking: None,
                default: false,
                source: "~/.ansi/models.toml",
                auth: ModelAuthStatus {
                    ready: false,
                    detail: "~/.codex/auth.json (run `codex login`)".to_owned(),
                },
            },
        ]);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 2, "{rendered}");
        assert!(lines[0].starts_with("* claude  "), "{rendered}");
        assert!(
            lines[0].contains("claude-sonnet-4-6 (thinking=high)"),
            "{rendered}"
        );
        assert!(
            lines[0].contains("ready (env ANTHROPIC_API_KEY)"),
            "{rendered}"
        );
        assert!(lines[1].starts_with("  codex   "), "{rendered}");
        assert!(
            lines[1].contains("missing (~/.codex/auth.json (run `codex login`))"),
            "{rendered}"
        );
    }

    #[test]
    fn format_model_doctor_renders_ok_with_latency_and_error_without_latency() {
        let rendered = format_model_doctor(&[
            ModelDoctorResult {
                name: "claude".to_owned(),
                model: "claude-sonnet-4-6".to_owned(),
                api: ModelApi::AnthropicMessages,
                url: "https://api.anthropic.com/v1/messages".to_owned(),
                thinking: None,
                default: true,
                source: "ansi.toml",
                ok: true,
                latency_ms: Some(142),
                detail: "ready".to_owned(),
            },
            ModelDoctorResult {
                name: "codex".to_owned(),
                model: "gpt-5.3-codex".to_owned(),
                api: ModelApi::CodexResponses,
                url: "https://chatgpt.com/backend-api/codex/responses".to_owned(),
                thinking: None,
                default: false,
                source: "~/.ansi/models.toml",
                ok: false,
                latency_ms: None,
                detail: "missing ~/.codex/auth.json".to_owned(),
            },
        ]);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines[0],
            "[ok] * claude (claude-sonnet-4-6, anthropic-messages, ansi.toml): ready (142ms)"
        );
        assert_eq!(
            lines[1],
            "[error] codex (gpt-5.3-codex, codex-responses, ~/.ansi/models.toml): missing ~/.codex/auth.json"
        );
    }
}
