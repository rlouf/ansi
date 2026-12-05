//! Implements REPL slash commands handled by [`InteractiveHost`]:
//! `/model`, `/diff`, `/compact`, `/cost`, and `/show`.

use std::process::Command;

use ansi_interpreter::{
    ActiveModelStatus, CostInspection, DiffInspection, ModelProfileEntry, ModelSwitchedInspection,
    ModelsInspection,
};
use ansi_journal::EventFilter;

use super::*;

const MAX_DIFF_LINES: usize = 120;

impl<S: LocalRuntime> InteractiveHost<S> {
    pub(super) fn handle_model(
        &mut self,
        profile: Option<String>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let Some(profile) = profile else {
            let active_profile = self
                .agent
                .model
                .as_ref()
                .and_then(ansi_manifest::ModelSpec::profile);
            let active = match model::selection(self.agent.model.as_ref(), &self.workspace) {
                Ok(selection) => ActiveModelStatus::Selected {
                    profile: active_profile.map(str::to_owned),
                    model: selection.name,
                    api: selection.api.as_str().to_owned(),
                },
                Err(error) => ActiveModelStatus::Unavailable {
                    reason: error.to_string(),
                },
            };
            let (profiles, list_error) = match model::list_profiles(&self.workspace) {
                Ok(entries) => (
                    entries
                        .into_iter()
                        .map(|entry| ModelProfileEntry {
                            active: active_profile == Some(entry.name.as_str()),
                            name: entry.name,
                            model: entry.model,
                            api: entry.api.as_str().to_owned(),
                            source: entry.source.to_string(),
                            default: entry.default,
                            auth_ready: entry.auth.ready,
                        })
                        .collect(),
                    None,
                ),
                Err(error) => (Vec::new(), Some(error.to_string())),
            };
            self.emit_inspection(
                InterpreterInspection::Models(Box::new(ModelsInspection {
                    active,
                    profiles,
                    list_error,
                })),
                emit,
            )?;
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
        self.emit_inspection(
            InterpreterInspection::ModelSwitched(Box::new(ModelSwitchedInspection {
                profile,
                model: selection.name,
                api: selection.api.as_str().to_owned(),
            })),
            emit,
        )?;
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
        let (patch, truncated_lines) = if diff.is_empty() {
            (String::new(), 0)
        } else {
            let lines: Vec<&str> = diff.lines().collect();
            if lines.len() > MAX_DIFF_LINES {
                let remaining = u64::try_from(lines.len() - MAX_DIFF_LINES).unwrap_or(u64::MAX);
                (lines[..MAX_DIFF_LINES].join("\n"), remaining)
            } else {
                (diff, 0)
            }
        };
        self.emit_inspection(
            InterpreterInspection::Diff(Box::new(DiffInspection {
                status,
                stat,
                patch,
                truncated_lines,
            })),
            emit,
        )?;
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
                let turns = u64::try_from(Projection::new(dispatch).turns(&session)?.len())
                    .unwrap_or(u64::MAX);
                let events = dispatch.list_events(&EventFilter {
                    session_id: Some(session),
                    ..EventFilter::default()
                })?;
                let mut model_calls = 0_u64;
                let mut usage_attempts = 0_u64;
                let mut input_tokens = 0_u64;
                let mut output_tokens = 0_u64;
                let mut total_tokens = 0_u64;
                let mut cache_read_tokens = 0_u64;
                let mut cache_creation_tokens = 0_u64;

                for event in events {
                    if event.event_type == MODEL_CALL_EVENT {
                        model_calls = model_calls.saturating_add(1);
                    } else if let Some(usage) = crate::projection::parse_attempt_usage(&event) {
                        usage_attempts = usage_attempts.saturating_add(1);
                        input_tokens = input_tokens.saturating_add(usage.input_tokens);
                        output_tokens = output_tokens.saturating_add(usage.output_tokens);
                        total_tokens = total_tokens.saturating_add(usage.total_tokens);
                        cache_read_tokens = cache_read_tokens.saturating_add(usage.cached_tokens);
                        cache_creation_tokens =
                            cache_creation_tokens.saturating_add(usage.cache_creation_tokens);
                    }
                }
                Ok(SessionUsageSummary {
                    turns,
                    model_calls,
                    usage_attempts,
                    input_tokens,
                    output_tokens,
                    total_tokens,
                    cache_read_tokens,
                    cache_creation_tokens,
                })
            })
            .map_err(|error| session_error(error.to_string()))?;

        self.emit_inspection(
            InterpreterInspection::Cost(Box::new(CostInspection {
                session: self.session_display_name().to_owned(),
                model: self.model_name(),
                turns: summary.turns,
                model_calls: summary.model_calls,
                usage_attempts: summary.usage_attempts,
                input_tokens: summary.input_tokens,
                output_tokens: summary.output_tokens,
                total_tokens: summary.total_tokens,
                cache_read_tokens: summary.cache_read_tokens,
                cache_creation_tokens: summary.cache_creation_tokens,
            })),
            emit,
        )?;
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
        let (provider, model_name) =
            match model::selection(self.agent.model.as_ref(), &self.workspace) {
                Ok(selection) => (selection.api.as_str().to_owned(), selection.name),
                Err(_) => (String::new(), String::new()),
            };
        let inspection = self.project(move |projection| match target {
            ansi_interpreter::ShowTarget::Turn(_) => Ok(projection
                .turn_inspection(&session, number)?
                .map(|turn| InterpreterInspection::Turn(Box::new(turn)))),
            ansi_interpreter::ShowTarget::Output(_) => Ok(projection
                .command_output(&session, number)?
                .map(|output| InterpreterInspection::CommandOutput(Box::new(output)))),
            ansi_interpreter::ShowTarget::Request(_) => Ok(projection
                .request(&session, number, &provider, &model_name)?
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
    turns: u64,
    model_calls: u64,
    usage_attempts: u64,
    input_tokens: u64,
    output_tokens: u64,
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
