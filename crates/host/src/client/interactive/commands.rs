//! Implements REPL slash commands handled by [`InteractiveHost`]:
//! `/model`, `/diff`, `/compact`, `/cost`, and `/show`.

use std::fmt::Write as _;
use std::process::Command;

use ansi_journal::EventFilter;

use super::*;

const MAX_DIFF_LINES: usize = 120;
const ATTEMPT_COMPLETED_EVENT: &str = "runtime.attempt.completed";

impl InteractiveHost {
    pub(super) fn handle_model(
        &mut self,
        profile: Option<String>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let Some(profile) = profile else {
            let mut out = String::new();
            let active_profile = self
                .agent
                .model
                .as_ref()
                .and_then(ansi_manifest::ModelSpec::profile);
            match model::selection(self.agent.model.as_ref(), &self.workspace) {
                Ok(selection) => {
                    if let Some(name) = active_profile {
                        let _ = writeln!(
                            out,
                            "active model: {name} ({}, {})",
                            selection.name, selection.api
                        );
                    } else {
                        let _ =
                            writeln!(out, "active model: {} ({})", selection.name, selection.api);
                    }
                }
                Err(error) => {
                    let _ = writeln!(out, "active model: unavailable ({error})");
                }
            }
            match model::list_profiles(&self.workspace) {
                Ok(profiles) if !profiles.is_empty() => {
                    out.push_str("available profiles:\n");
                    for entry in profiles {
                        let default_tag = if entry.default { ", default" } else { "" };
                        let auth_tag = if entry.auth.ready {
                            ""
                        } else {
                            ", missing auth"
                        };
                        let active_tag = if active_profile == Some(entry.name.as_str()) {
                            " *"
                        } else {
                            ""
                        };
                        let _ = writeln!(
                            out,
                            "  {}{active_tag}: {} ({}) [{}{default_tag}{auth_tag}]",
                            entry.name, entry.model, entry.api, entry.source
                        );
                    }
                    out.push_str("use /model PROFILE to switch");
                }
                Ok(_) => {
                    out.push_str(
                        "no model profiles configured (set ANTHROPIC_API_KEY / OPENAI_API_KEY or add [[models]] to ~/.ansi/models.toml)",
                    );
                }
                Err(error) => {
                    let _ = write!(out, "cannot list model profiles: {error}");
                }
            }
            emit(InterpreterEvent::Notice(out.trim_end().to_owned()));
            return Ok(InterpreterOutcome::Continue);
        };

        if matches!(self.invocation, InvocationContext::Delegated { .. }) {
            return Err(session_error(
                "cannot override a retained job's pinned model",
            ));
        }
        let spec = ansi_manifest::ModelSpec::new(profile.clone());
        let selection = model::selection(Some(&spec), &self.workspace).map_err(session_error)?;
        let agent = agent_with_model(self.agent.clone(), Some(&spec))?;
        let mut agents: BTreeMap<String, AgentSpec> = self
            .revision
            .agents()
            .map(|entry| (entry.slug.clone(), entry.clone()))
            .collect();
        agents.insert(agent.slug.clone(), agent.clone());
        let revision = ProjectRevision::from_agents_with_assets(
            &self.workspace,
            agents,
            self.revision.all_agent_assets().clone(),
        )?;
        self.backend.record_revision(&revision)?;
        self.agent = agent;
        self.revision = revision;
        emit(InterpreterEvent::Notice(format!(
            "switched model to {profile} ({}, {})",
            selection.name, selection.api
        )));
        Ok(InterpreterOutcome::Continue)
    }

    pub(super) fn handle_diff(
        &self,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let inside = Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(&self.workspace)
            .output();
        match inside {
            Ok(output) if output.status.success() => {}
            Ok(_) => {
                emit(InterpreterEvent::Notice("not a git repository".to_owned()));
                return Ok(InterpreterOutcome::Continue);
            }
            Err(error) => {
                emit(InterpreterEvent::Notice(format!(
                    "git is unavailable: {error}"
                )));
                return Ok(InterpreterOutcome::Continue);
            }
        }

        let status = run_git(&self.workspace, &["status", "--short"]);
        let stat = run_git(&self.workspace, &["diff", "--stat"]);
        let diff = run_git(&self.workspace, &["diff"]);
        if status.is_empty() && diff.is_empty() {
            emit(InterpreterEvent::Notice("working tree is clean".to_owned()));
            return Ok(InterpreterOutcome::Continue);
        }

        let mut sections = Vec::new();
        if !status.is_empty() {
            sections.push(format!("status:\n{status}"));
        }
        if !stat.is_empty() {
            sections.push(format!("diffstat:\n{stat}"));
        }
        if !diff.is_empty() {
            let lines: Vec<&str> = diff.lines().collect();
            if lines.len() > MAX_DIFF_LINES {
                let shown = lines[..MAX_DIFF_LINES].join("\n");
                let remaining = lines.len() - MAX_DIFF_LINES;
                sections.push(format!(
                    "{shown}\n… ({remaining} more lines; run `git diff` for full output)"
                ));
            } else {
                sections.push(diff);
            }
        }
        emit(InterpreterEvent::Notice(sections.join("\n\n")));
        Ok(InterpreterOutcome::Continue)
    }

    pub(super) fn handle_compact(
        &mut self,
        focus: Option<String>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let mut prompt = String::from(
            "Inspect `/context/status` (or `/context/current.json`) and compact older completed turns \
             using `/context/compact` to free context window space while preserving key decisions, \
             file paths, and open work. Briefly summarize what was compacted.",
        );
        if let Some(focus) = focus {
            prompt.push_str("\n\nFocus on preserving: ");
            prompt.push_str(&focus);
        }
        self.text(prompt, emit)
    }

    pub(super) fn handle_cost(
        &self,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let session = self.session.clone();
        let summary = self
            .backend
            .query(move |dispatch| {
                let turns = Projection::new(dispatch).turns(&session)?.len();
                let events = dispatch.list_events(&EventFilter {
                    session_id: Some(session),
                    ..EventFilter::default()
                })?;
                let mut model_calls = 0_u64;
                let mut usage_attempts = 0_u64;
                let mut prompt_tokens = 0_u64;
                let mut completion_tokens = 0_u64;
                let mut total_tokens = 0_u64;
                let mut cache_read_tokens = 0_u64;
                let mut cache_creation_tokens = 0_u64;

                for event in events {
                    if event.event_type == MODEL_CALL_EVENT {
                        model_calls = model_calls.saturating_add(1);
                    } else if event.event_type == ATTEMPT_COMPLETED_EVENT
                        && let Some(usage) = event
                            .payload
                            .get("result")
                            .and_then(|result| result.get("usage"))
                            .and_then(Value::as_object)
                    {
                        usage_attempts = usage_attempts.saturating_add(1);
                        let prompt = usage
                            .get("prompt_tokens")
                            .or_else(|| usage.get("input_tokens"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let completion = usage
                            .get("completion_tokens")
                            .or_else(|| usage.get("output_tokens"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let total = usage
                            .get("total_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or_else(|| prompt.saturating_add(completion));
                        let cache_read = usage
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let cache_create = usage
                            .get("cache_creation_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        prompt_tokens = prompt_tokens.saturating_add(prompt);
                        completion_tokens = completion_tokens.saturating_add(completion);
                        total_tokens = total_tokens.saturating_add(total);
                        cache_read_tokens = cache_read_tokens.saturating_add(cache_read);
                        cache_creation_tokens = cache_creation_tokens.saturating_add(cache_create);
                    }
                }
                Ok(SessionUsageSummary {
                    turns,
                    model_calls,
                    usage_attempts,
                    prompt_tokens,
                    completion_tokens,
                    total_tokens,
                    cache_read_tokens,
                    cache_creation_tokens,
                })
            })
            .map_err(|error| session_error(error.to_string()))?;

        let model_label = self
            .model_name()
            .unwrap_or_else(|| "unconfigured".to_owned());
        let mut out = format!(
            "session: {} · model: {model_label}\nturns: {} · model calls: {}",
            self.session_display_name(),
            summary.turns,
            summary.model_calls,
        );
        if summary.usage_attempts > 0 {
            let _ = write!(
                out,
                "\ntokens: {} input · {} output · {} total",
                format_count(summary.prompt_tokens),
                format_count(summary.completion_tokens),
                format_count(summary.total_tokens),
            );
            if summary.cache_read_tokens > 0 || summary.cache_creation_tokens > 0 {
                let _ = write!(
                    out,
                    " (cache read: {}, cache write: {})",
                    format_count(summary.cache_read_tokens),
                    format_count(summary.cache_creation_tokens),
                );
            }
        } else {
            out.push_str("\ntokens: no provider usage telemetry recorded yet");
        }
        emit(InterpreterEvent::Notice(out));
        Ok(InterpreterOutcome::Continue)
    }

    pub(super) fn handle_show(
        &self,
        target: ansi_interpreter::ShowTarget,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let session = self.session.clone();
        let requested = match &target {
            ansi_interpreter::ShowTarget::Turn(turn)
            | ansi_interpreter::ShowTarget::Output(turn)
            | ansi_interpreter::ShowTarget::Request(turn) => *turn,
        };
        let number = match requested {
            Some(turn) => turn,
            None => {
                let count = self.turns(&self.session)?.len();
                if count == 0 {
                    emit(InterpreterEvent::Notice(
                        "no submitted turns yet".to_owned(),
                    ));
                    return Ok(InterpreterOutcome::Continue);
                }
                u64::try_from(count).unwrap_or(u64::MAX)
            }
        };
        let inspection = self.project(move |projection| match target {
            ansi_interpreter::ShowTarget::Turn(_) => Ok(projection
                .turn_inspection(&session, number)?
                .map(|turn| InterpreterInspection::Turn(Box::new(turn)))),
            ansi_interpreter::ShowTarget::Output(_) => Ok(projection
                .command_output(&session, number)?
                .map(|output| InterpreterInspection::CommandOutput(Box::new(output)))),
            ansi_interpreter::ShowTarget::Request(_) => Ok(projection
                .request(&session, number, "", "")?
                .map(|request| InterpreterInspection::Request(Box::new(request)))),
        })?;
        match inspection {
            Some(inspection) => self.emit_inspection(inspection, emit)?,
            None => emit(InterpreterEvent::Notice(format!(
                "turn {number} has no recorded details"
            ))),
        }
        Ok(InterpreterOutcome::Continue)
    }
}

struct SessionUsageSummary {
    turns: usize,
    model_calls: u64,
    usage_attempts: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
}

fn run_git(workspace: &Path, args: &[&str]) -> String {
    Command::new("git")
        .args(args)
        .current_dir(workspace)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim_end()
                .to_owned()
        })
        .unwrap_or_default()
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
