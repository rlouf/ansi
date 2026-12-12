//! Built-in `ansi-agent` session runner: resolves model profiles, initializes
//! `/context/` virtual memory, executes lifecycle hooks, and runs the native
//! tool loop inside the session's VM shell.

use std::sync::Arc;

use ansi_manifest::RunnerKind;

use super::hooks::{PreparedHooks, VmCommandHooks, VmPreFinishCheck, hook_timeout};
use super::invocation::{
    agent_bash_limits, agent_invocation, execution_failed, model_gateway, web_search_config,
};
use super::runner::{
    ExtraTool, PreparedTurn, RunnerCapabilities, RunnerOutcome, RunnerTurn, SessionRunner,
};
use super::shell::VmShellRunner;
use super::sink::{
    RuntimeAgentObserver, RuntimeContextStateProvider, RuntimeDraftRecorder, RuntimeSteerInbox,
};
use super::{
    AgentExecutionError, AgentTask, SystemClock, UuidIdSource, attempt_completion,
    format_timestamp_now, model,
};

/// Built-in [`SessionRunner`] backed by `crates/agent`.
pub(super) struct NativeRunner;

impl SessionRunner for NativeRunner {
    fn kind(&self) -> RunnerKind {
        RunnerKind::Native
    }

    fn capabilities(&self) -> RunnerCapabilities {
        RunnerCapabilities {
            context_vm: true,
            hooks: true,
            exact_request_replay: true,
            interactive_pty: true,
        }
    }

    fn prepare_turn(&self, task: &AgentTask) -> Result<PreparedTurn, AgentExecutionError> {
        let resolved_model = resolve_model(task)?;
        let web_search = web_search_config(task, &resolved_model)?;
        let operation = web_search.map(|config| {
            Arc::new(crate::services::web::WebSearch::new(config))
                as Arc<dyn crate::services::Operation>
        });
        Ok(PreparedTurn {
            extra_tools: vec![ExtraTool {
                group: "web".to_owned(),
                name: "search".to_owned(),
                operation,
            }],
            resolved_model: Some(resolved_model),
        })
    }

    fn run_turn(&self, turn: &RunnerTurn<'_>) -> Result<RunnerOutcome, AgentExecutionError> {
        let task = turn.task;
        let resolved_model = match turn.resolved_model {
            Some(model) => model.clone(),
            None => resolve_model(task)?,
        };
        let Some(workspace_utf8) = turn.workspace.to_str() else {
            return Err(execution_failed(
                "the agent base directory is not valid UTF-8",
            ));
        };
        let mut gateway = model_gateway(task, &resolved_model)?;
        let bash = ansi_agent::bash_capability_with_max_timeout(86_400.0);
        let capabilities = vec![bash];
        let invocation = agent_invocation(task, resolved_model, workspace_utf8, turn.prompt)?;
        let Ok(runtime) = crate::io_runtime::io_runtime() else {
            return Err(execution_failed("the native agent runtime cannot start"));
        };

        let context_meta = crate::services::context::ContextRunMeta {
            run_id: Some(task.run_id.clone()),
            turn_id: task.event.turn_id.clone(),
            history: Some(
                task.history
                    .timeline
                    .iter()
                    .chain(turn.prompt.trigger.as_ref())
                    .map(Into::into)
                    .collect(),
            ),
        };
        turn.environment
            .begin_context(
                &task.session_id,
                task.history.context_state.clone(),
                context_meta,
            )
            .map_err(|error| {
                execution_failed(format!("cannot initialize /context namespace: {error}"))
            })?;

        let prepared_hooks = PreparedHooks::load(&task.agent_assets).map_err(execution_failed)?;
        let path_prelude = turn.path_prelude.map(str::to_owned);
        let commands = VmShellRunner {
            environment: Arc::clone(turn.environment),
            session: task.session_id.clone(),
            run: task.run_id.clone(),
            sink: task.event_sink.clone(),
            workspace: turn.workspace.to_path_buf(),
            path_prelude: path_prelude.clone(),
        };
        let bash_limits = agent_bash_limits(&task.agent);
        let timeout = hook_timeout(bash_limits.default_timeout_seconds);
        let command_hooks = VmCommandHooks {
            environment: Arc::clone(turn.environment),
            session: task.session_id.clone(),
            workspace: turn.workspace.to_path_buf(),
            agent_slug: task.agent.slug.clone(),
            pre_command: prepared_hooks.pre_command,
            post_command: prepared_hooks.post_command,
            timeout,
            path_prelude: path_prelude.clone(),
        };
        let output_spill = ContextOutputSpill {
            environment: Arc::clone(turn.environment),
            session: task.session_id.clone(),
        };
        let mut executor = ansi_agent::ShellExecutor::new(commands)
            .with_limits(bash_limits)
            .with_hooks(command_hooks)
            .with_output_spill(output_spill);
        let mut observer = RuntimeAgentObserver::new(task, Arc::clone(turn.environment));
        let mut recorder = RuntimeDraftRecorder::new(task.event_sink.clone());
        let mut ids = UuidIdSource::new("agent");
        let clock = SystemClock;
        let has_pre_finish = !prepared_hooks.pre_finish.is_empty();
        let pre_finish_retries = task
            .agent
            .limits
            .as_ref()
            .and_then(|limits| limits.hook_retries)
            .and_then(|retries| usize::try_from(retries).ok())
            .unwrap_or(2);
        let mut pre_finish = VmPreFinishCheck {
            environment: Arc::clone(turn.environment),
            session: task.session_id.clone(),
            workspace: turn.workspace.to_path_buf(),
            agent_slug: task.agent.slug.clone(),
            scripts: prepared_hooks.pre_finish,
            timeout,
            path_prelude,
        };
        let mut context_provider =
            RuntimeContextStateProvider::new(&task.session_id, Arc::clone(turn.environment));
        let mut steer_inbox =
            RuntimeSteerInbox::new(task.session_id.clone(), task.event_sink.clone());

        // The footer tells the agent about mail it has not read, so it need
        // not poll its mailbox to learn that something arrived.
        let mail_note = || turn.environment.mail_note(&task.session_id).ok().flatten();
        let runner = ansi_agent::AgentRunner::new(
            &capabilities,
            &mut gateway,
            &mut executor,
            &mut observer,
            &mut recorder,
            &mut ids,
            turn.cancellation,
            &clock,
        )
        .with_context_state_provider(&mut context_provider)
        .with_steer_inbox(&mut steer_inbox)
        .with_usage_meter(true)
        .with_meter_note(&mail_note);
        let runner = if has_pre_finish {
            runner.with_pre_finish_check(&mut pre_finish, pre_finish_retries)
        } else {
            runner
        };
        let result = runtime
            .block_on(runner.run(&invocation))
            .map_err(|error| execution_failed(error.to_string()))?;

        let cancelled = ansi_agent::AbortSignal::reason(turn.cancellation).is_some();
        let completion = attempt_completion(format_timestamp_now(), &result)
            .map_err(|error| execution_failed(error.to_string()))?;
        Ok(RunnerOutcome {
            completion,
            structured_output: result.structured_output,
            cancelled,
        })
    }
}

struct ContextOutputSpill {
    environment: Arc<crate::environment::Environment>,
    session: String,
}

impl ansi_agent::OutputSpill for ContextOutputSpill {
    fn spill(&mut self, stream: &str, content: &str) -> Option<String> {
        self.environment
            .record_context_output(&self.session, stream, content)
            .ok()
    }
}

fn resolve_model(task: &AgentTask) -> Result<model::ModelSelection, AgentExecutionError> {
    model::resolve_loaded(
        task.agent.model.as_ref(),
        &task.project_root,
        task.project_config.as_deref(),
        &task.session_id,
    )
    .map(|resolved| resolved.selection)
    .map_err(|error| {
        execution_failed(format!(
            "cannot resolve a model for agent {:?}: {error}",
            task.agent.slug
        ))
    })
}
