//! External CLI session runners (`claude` and `codex`) executed headlessly
//! inside the session's sandboxed VM while projecting JSONL output into live
//! TUI observations and durable journal events.
//!
//! Credentials never enter the VM: when the host LLM proxy is active,
//! `ANSI_LLM_PROXY_URL` points to the in-sandbox loopback bridge and these
//! runners wire `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL` through it.

mod stream;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::time::Duration;

use ansi_agent::{AbortSignal as _, Observation};
use ansi_dispatch::{AttemptCompletion, AttemptCompletionDisposition, Dispatch};
use ansi_journal::{DraftEvent, EventFilter};
use ansi_manifest::RunnerKind;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use self::stream::{ProjectedStep, parse_claude_stream, parse_codex_stream};

use super::invocation::execution_failed;
use super::runner::{RunnerCapabilities, RunnerOutcome, RunnerTurn, SessionRunner};
use super::{AgentExecutionError, AgentProgress, AgentTask, format_timestamp_now};
use crate::event_types::{
    EXTERNAL_SESSION_BOUND, MODEL_CALL_COMPLETED, TOOL_CALL_COMPLETED, TOOL_CALL_FAILED,
    TOOL_CALL_STARTED,
};
use crate::timeline;

const DEFAULT_EXTERNAL_TURN_TIMEOUT_SECONDS: f64 = 600.0;

/// Headless Claude Code CLI runner (`runner: claude`).
pub(super) struct ClaudeRunner;

/// Headless Codex CLI runner (`runner: codex`).
pub(super) struct CodexRunner;

const fn external_capabilities() -> RunnerCapabilities {
    RunnerCapabilities {
        context_vm: false,
        hooks: false,
        exact_request_replay: false,
        interactive_pty: true,
    }
}

impl SessionRunner for ClaudeRunner {
    fn kind(&self) -> RunnerKind {
        RunnerKind::Claude
    }

    fn capabilities(&self) -> RunnerCapabilities {
        external_capabilities()
    }

    fn run_turn(&self, turn: &RunnerTurn<'_>) -> Result<RunnerOutcome, AgentExecutionError> {
        run_external_turn(turn, ExternalKind::Claude)
    }
}

impl SessionRunner for CodexRunner {
    fn kind(&self) -> RunnerKind {
        RunnerKind::Codex
    }

    fn capabilities(&self) -> RunnerCapabilities {
        external_capabilities()
    }

    fn run_turn(&self, turn: &RunnerTurn<'_>) -> Result<RunnerOutcome, AgentExecutionError> {
        run_external_turn(turn, ExternalKind::Codex)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExternalKind {
    Claude,
    Codex,
}

impl ExternalKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

fn run_external_turn(
    turn: &RunnerTurn<'_>,
    kind: ExternalKind,
) -> Result<RunnerOutcome, AgentExecutionError> {
    let task = turn.task;
    let previous_external_id =
        lookup_external_session(turn.database, &task.session_id, kind.as_str());
    let mounted_tools = turn
        .environment
        .mounted_tool_groups(&task.session_id)
        .unwrap_or_default();
    let (objective, instructions) = build_turn_prompt(task, &mounted_tools);
    let command = match kind {
        ExternalKind::Claude => build_claude_command(
            task,
            turn.path_prelude,
            previous_external_id.as_deref(),
            &objective,
            &instructions,
        ),
        ExternalKind::Codex => build_codex_command(
            task,
            turn.path_prelude,
            previous_external_id.as_deref(),
            &objective,
            &instructions,
        ),
    };
    let timeout_seconds = task
        .agent
        .limits
        .as_ref()
        .and_then(|limits| limits.command_timeout_seconds)
        .unwrap_or(DEFAULT_EXTERNAL_TURN_TIMEOUT_SECONDS)
        .max(1.0);
    let mut started = || Ok(());
    let output = turn
        .environment
        .run(
            &task.session_id,
            turn.workspace,
            &command,
            Duration::from_secs_f64(timeout_seconds),
            turn.cancellation,
            &mut started,
        )
        .map_err(|error| {
            execution_failed(format!(
                "external runner {:?} failed to execute: {error}",
                kind.as_str()
            ))
        })?;

    if turn.cancellation.reason().is_some() {
        return Ok(RunnerOutcome {
            completion: AttemptCompletion::new(
                format_timestamp_now(),
                AttemptCompletionDisposition::Cancelled,
                Map::new(),
                Vec::new(),
            ),
            structured_output: None,
            cancelled: true,
        });
    }

    let parsed = match kind {
        ExternalKind::Claude => parse_claude_stream(&output.stdout),
        ExternalKind::Codex => parse_codex_stream(&output.stdout),
    };

    if let Some(external_id) = parsed.external_session_id.as_deref()
        && previous_external_id.as_deref() != Some(external_id)
    {
        record_external_session(task, kind.as_str(), external_id)?;
    }

    emit_projected_steps(task, &parsed.steps)?;

    if output.timed_out {
        return Err(execution_failed(format!(
            "external runner {:?} timed out after {timeout_seconds}s",
            kind.as_str()
        )));
    }
    if let Some(error) = parsed.error {
        return Err(execution_failed(format!(
            "external runner {:?} reported an error: {error}",
            kind.as_str()
        )));
    }
    if output.status != 0 {
        let stderr = output.stderr.trim();
        let detail = if stderr.is_empty() {
            format!(
                "external runner {:?} exited with status {}",
                kind.as_str(),
                output.status
            )
        } else {
            format!(
                "external runner {:?} exited with status {}: {stderr}",
                kind.as_str(),
                output.status
            )
        };
        return Err(execution_failed(detail));
    }

    let final_answer = if parsed.final_answer.is_empty() {
        output.stdout.trim().to_owned()
    } else {
        parsed.final_answer
    };
    if !final_answer.is_empty() {
        record_final_answer(task, &final_answer)?;
    }

    let mut metadata = Map::new();
    metadata.insert(
        "final_answer".to_owned(),
        Value::String(final_answer.clone()),
    );
    metadata.insert("runner".to_owned(), Value::String(kind.as_str().to_owned()));
    if let Some(external_id) = parsed.external_session_id.or(previous_external_id) {
        metadata.insert("external_session_id".to_owned(), Value::String(external_id));
    }
    if let Some(usage) = parsed.usage {
        metadata.insert("usage".to_owned(), Value::Object(usage));
    }

    Ok(RunnerOutcome {
        completion: AttemptCompletion::new(
            format_timestamp_now(),
            AttemptCompletionDisposition::Succeeded,
            metadata,
            Vec::new(),
        ),
        structured_output: None,
        cancelled: false,
    })
}

fn lookup_external_session(database: &Path, session_id: &str, runner: &str) -> Option<String> {
    let dispatch = Dispatch::open_read_only(database).ok()?;
    let events = dispatch
        .list_events(&EventFilter {
            session_id: Some(session_id.to_owned()),
            event_type: Some(EXTERNAL_SESSION_BOUND.to_owned()),
            ..EventFilter::default()
        })
        .ok()?;
    events.into_iter().rev().find_map(|event| {
        if event.payload.get("runner").and_then(Value::as_str) != Some(runner) {
            return None;
        }
        event
            .payload
            .get("external_session_id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    })
}

fn record_external_session(
    task: &AgentTask,
    runner: &str,
    external_id: &str,
) -> Result<(), AgentExecutionError> {
    let Some(sink) = &task.event_sink else {
        return Ok(());
    };
    let mut payload = Map::new();
    payload.insert("runner".to_owned(), Value::String(runner.to_owned()));
    payload.insert(
        "external_session_id".to_owned(),
        Value::String(external_id.to_owned()),
    );
    let draft = DraftEvent {
        event_type: EXTERNAL_SESSION_BOUND.to_owned(),
        source: format!("agent:{}", task.agent.slug),
        payload,
        idempotency_key: None,
        caused_by: Some(task.event.id.clone()),
        session_id: Some(task.session_id.clone()),
        run_id: Some(task.run_id.clone()),
        turn_id: task.event.turn_id.clone(),
    };
    let event_id = format!("runner-session-{}", Uuid::new_v4());
    sink.record(&event_id, &draft)
        .map_err(|error| execution_failed(error.to_string()))?;
    Ok(())
}

fn record_final_answer(task: &AgentTask, content: &str) -> Result<(), AgentExecutionError> {
    let Some(sink) = &task.event_sink else {
        return Ok(());
    };
    let mut payload = Map::new();
    payload.insert("content".to_owned(), Value::String(content.to_owned()));
    let draft = DraftEvent {
        event_type: MODEL_CALL_COMPLETED.to_owned(),
        source: format!("agent:{}", task.agent.slug),
        payload,
        idempotency_key: None,
        caused_by: Some(task.event.id.clone()),
        session_id: Some(task.session_id.clone()),
        run_id: Some(task.run_id.clone()),
        turn_id: task.event.turn_id.clone(),
    };
    let event_id = format!("runner-answer-{}", Uuid::new_v4());
    sink.record(&event_id, &draft)
        .map_err(|error| execution_failed(error.to_string()))?;
    Ok(())
}

fn emit_projected_steps(
    task: &AgentTask,
    steps: &[ProjectedStep],
) -> Result<(), AgentExecutionError> {
    let Some(sink) = &task.event_sink else {
        return Ok(());
    };
    let observe = |observation: Observation| {
        sink.observe(AgentProgress {
            queue_item_id: task.queue_item_id.clone(),
            agent_slug: task.agent.slug.clone(),
            session_id: task.session_id.clone(),
            run_id: task.run_id.clone(),
            observation,
        });
    };
    for step in steps {
        match step {
            ProjectedStep::TextDelta(text) if !text.is_empty() => {
                observe(Observation::TextDelta { text: text.clone() });
            }
            ProjectedStep::ReasoningDelta(text) if !text.is_empty() => {
                observe(Observation::ReasoningDelta { text: text.clone() });
            }
            ProjectedStep::ToolStarted {
                name,
                capability_id,
                input,
            } => {
                observe(Observation::ToolCallStarted {
                    name: name.clone(),
                    capability_id: capability_id.clone(),
                    input: input.clone(),
                });
                let mut payload = Map::new();
                payload.insert("name".to_owned(), Value::String(name.clone()));
                if let Some(id) = capability_id {
                    payload.insert(
                        "capability_id".to_owned(),
                        Value::String(id.as_str().to_owned()),
                    );
                }
                payload.insert("input".to_owned(), Value::Object(input.clone()));
                let draft = DraftEvent {
                    event_type: TOOL_CALL_STARTED.to_owned(),
                    source: format!("agent:{}", task.agent.slug),
                    payload,
                    idempotency_key: None,
                    caused_by: Some(task.event.id.clone()),
                    session_id: Some(task.session_id.clone()),
                    run_id: Some(task.run_id.clone()),
                    turn_id: task.event.turn_id.clone(),
                };
                let event_id = format!("runner-tool-start-{}", Uuid::new_v4());
                sink.record(&event_id, &draft)
                    .map_err(|error| execution_failed(error.to_string()))?;
            }
            ProjectedStep::ToolFinished {
                name,
                capability_id,
                ok,
                result,
            } => {
                let status = if *ok { "completed" } else { "failed" };
                observe(Observation::ToolCallFinished {
                    name: name.clone(),
                    capability_id: capability_id.clone(),
                    status: status.to_owned(),
                    result: result.clone(),
                });
                let mut payload = Map::new();
                payload.insert("name".to_owned(), Value::String(name.clone()));
                if let Some(id) = capability_id {
                    payload.insert(
                        "capability_id".to_owned(),
                        Value::String(id.as_str().to_owned()),
                    );
                }
                payload.insert("result".to_owned(), Value::Object(result.clone()));
                let draft = DraftEvent {
                    event_type: if *ok {
                        TOOL_CALL_COMPLETED.to_owned()
                    } else {
                        TOOL_CALL_FAILED.to_owned()
                    },
                    source: format!("agent:{}", task.agent.slug),
                    payload,
                    idempotency_key: None,
                    caused_by: Some(task.event.id.clone()),
                    session_id: Some(task.session_id.clone()),
                    run_id: Some(task.run_id.clone()),
                    turn_id: task.event.turn_id.clone(),
                };
                let event_id = format!("runner-tool-finish-{}", Uuid::new_v4());
                sink.record(&event_id, &draft)
                    .map_err(|error| execution_failed(error.to_string()))?;
            }
            ProjectedStep::TextDelta(_) | ProjectedStep::ReasoningDelta(_) => {}
        }
    }
    Ok(())
}

/// Builds the turn objective and unified instructions (skills, mounted tools,
/// and Plan 9 namespace guide) for an external runner turn.
fn build_turn_prompt(
    task: &AgentTask,
    mounted_tools: &[(String, Option<String>)],
) -> (String, String) {
    let objective = match timeline::user_message(&task.event) {
        Some(message) => message.to_owned(),
        None => {
            let event_json = serde_json::to_string_pretty(&json!({
                "id": task.event.id,
                "type": task.event.event_type,
                "source": task.event.source,
                "payload": task.event.payload,
            }))
            .unwrap_or_else(|_| "{}".to_owned());
            format!(
                "Handle the event {}.\n\nTriggering event JSON:\n```json\n{}\n```",
                task.event.event_type, event_json
            )
        }
    };
    let mut instructions = crate::skills::instructions_with_skills_and_roots(
        &task.agent,
        &task.project_root,
        &task.agent_assets.skill_roots,
    );
    instructions.push_str(&super::invocation::mounted_tools_section(mounted_tools));
    instructions.push_str("\n\n");
    instructions.push_str(PLAN9_RUNNER_GUIDE);
    if !task.agent.mounts.is_empty() {
        instructions.push_str("\n\nMounted agent resources in your Plan 9 namespace:");
        for mount in &task.agent.mounts {
            instructions.push_str(&format!("\n- {} ({})", mount.path(), mount.mode.as_str()));
        }
    }
    (objective, instructions)
}

/// Shared Plan 9 OS environment summary injected into external runner prompts.
pub const PLAN9_RUNNER_GUIDE: &str = "You are running inside an ANSI Plan 9 OS (a sandboxed Linux micro-VM with no general internet access; provider credentials stay on the host). Everything is a file mounted at `/`.\n\
- You start at `/`. Read `/help` for the runtime map and `/workspace/AGENTS.md` (when present) for project instructions.\n\
- Project files live at `/workspace` (read/write); build caches live at `/cache`.\n\
- Unified tools & MCP plugins: inspect `/tools/help` (and `/tools/<plugin>/help`) and run granted tools directly as `/tools/<plugin>/<tool> --flag value` (pass `--help` or `--ansi-describe` for usage).\n\
- Skills: inspect `/skills/help` and read `/skills/<name>/SKILL.md`.\n\
- Events: inspect `/events/help` and `/events/trigger.json`; run `/events/publish --help` to stage downstream events.\n\
- Peer agents: inspect `/sessions/help`; run `/sessions/spawn --help` to delegate and read `/sessions/<id>/turns/<n>/answer` to wait.\n\
- Host UTC clock: read `/now`.";

fn build_claude_command(
    task: &AgentTask,
    path_prelude: Option<&str>,
    resume_id: Option<&str>,
    objective: &str,
    instructions: &str,
) -> String {
    let mut argv = if let Some(custom) = custom_command(task) {
        custom
    } else {
        vec![
            "claude".to_owned(),
            "-p".to_owned(),
            "--output-format".to_owned(),
            "stream-json".to_owned(),
            "--verbose".to_owned(),
            "--dangerously-skip-permissions".to_owned(),
        ]
    };
    if let Some(ext_id) = resume_id {
        argv.push("--resume".to_owned());
        argv.push(ext_id.to_owned());
    }
    if let Some(model_name) = task
        .agent
        .model
        .as_ref()
        .and_then(|spec| spec.profile.as_deref())
        && !model_name.trim().is_empty()
    {
        argv.push("--model".to_owned());
        argv.push(model_name.to_owned());
    }
    if !instructions.trim().is_empty() {
        argv.push("--append-system-prompt".to_owned());
        argv.push(instructions.to_owned());
    }
    argv.push("--".to_owned());
    argv.push(objective.to_owned());

    let mut script = String::from("cd /; ");
    if let Some(prelude) = path_prelude {
        script.push_str(prelude);
    }
    script.push_str(
        "if [ -n \"${ANSI_LLM_PROXY_URL:-}\" ]; then \
         export ANTHROPIC_BASE_URL=\"${ANSI_LLM_PROXY_URL}/anthropic\"; \
         export ANTHROPIC_API_KEY='ansi-host-managed'; \
         fi; \
         export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1; ",
    );
    append_runner_env_exports(&mut script, objective, instructions, resume_id);
    script.push_str(&join_shell_argv(&argv));
    script
}

fn build_codex_command(
    task: &AgentTask,
    path_prelude: Option<&str>,
    resume_id: Option<&str>,
    objective: &str,
    instructions: &str,
) -> String {
    let prompt = if resume_id.is_some() || instructions.trim().is_empty() {
        objective.to_owned()
    } else {
        format!("{instructions}\n\n---\n\n{objective}")
    };
    let custom = custom_command(task);
    let is_custom = custom.is_some();
    let mut tail_argv = if let Some(mut cmd) = custom {
        if let Some(ext_id) = resume_id {
            cmd.push("--resume".to_owned());
            cmd.push(ext_id.to_owned());
        }
        cmd
    } else if let Some(ext_id) = resume_id {
        vec![
            "exec".to_owned(),
            "resume".to_owned(),
            ext_id.to_owned(),
            "--json".to_owned(),
            "--dangerously-bypass-approvals-and-sandbox".to_owned(),
        ]
    } else {
        vec![
            "exec".to_owned(),
            "--json".to_owned(),
            "--dangerously-bypass-approvals-and-sandbox".to_owned(),
        ]
    };
    if let Some(model_name) = task
        .agent
        .model
        .as_ref()
        .and_then(|spec| spec.profile.as_deref())
        && !model_name.trim().is_empty()
    {
        tail_argv.push("--model".to_owned());
        tail_argv.push(model_name.to_owned());
    }
    tail_argv.push(prompt);

    let proxy_prefix = crate::llm_proxy::preferred_codex_proxy_prefix();
    let mut script = String::from("cd /; ");
    if let Some(prelude) = path_prelude {
        script.push_str(prelude);
    }
    script.push_str(&format!(
        "if [ -n \"${{ANSI_LLM_PROXY_URL:-}}\" ]; then \
         export OPENAI_BASE_URL=\"${{ANSI_LLM_PROXY_URL}}{proxy_prefix}\"; \
         export OPENAI_API_KEY='ansi-host-managed'; \
         fi; "
    ));
    append_runner_env_exports(&mut script, objective, instructions, resume_id);
    if is_custom {
        script.push_str(&join_shell_argv(&tail_argv));
    } else {
        script.push_str(&format!(
            "if [ -n \"${{ANSI_LLM_PROXY_URL:-}}\" ]; then \
             codex -c 'model_provider=\"ansi\"' \
             -c \"model_providers.ansi={{name=\\\"ANSI\\\",base_url=\\\"${{ANSI_LLM_PROXY_URL}}{proxy_prefix}\\\",wire_api=\\\"responses\\\",supports_websockets=false,env_key=\\\"OPENAI_API_KEY\\\"}}\" {}; \
             else codex {}; fi",
            join_shell_argv(&tail_argv),
            join_shell_argv(&tail_argv),
        ));
    }
    script
}

fn custom_command(task: &AgentTask) -> Option<Vec<String>> {
    task.agent
        .runner
        .as_ref()
        .filter(|spec| !spec.command.is_empty())
        .map(|spec| spec.command.clone())
}

fn append_runner_env_exports(
    script: &mut String,
    objective: &str,
    instructions: &str,
    resume_id: Option<&str>,
) {
    script.push_str("export ANSI_RUNNER_OBJECTIVE=");
    script.push_str(&shell_quote(objective));
    script.push_str("; export ANSI_RUNNER_SYSTEM_PROMPT=");
    script.push_str(&shell_quote(instructions));
    script.push_str("; ");
    if let Some(ext_id) = resume_id {
        script.push_str("export ANSI_RUNNER_RESUME_ID=");
        script.push_str(&shell_quote(ext_id));
        script.push_str("; ");
    } else {
        script.push_str("unset ANSI_RUNNER_RESUME_ID; ");
    }
}

fn shell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn join_shell_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}
