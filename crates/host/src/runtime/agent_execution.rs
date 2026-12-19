//! Runs one claimed agent invocation outside the actor: mounts the session's
//! shared 9P surfaces (`/tools`, `/events`, `/skills`, `/agent/bin`, `/agents`),
//! dispatches turn execution to the configured [`SessionRunner`], and commits
//! staged event proposals on completion.
//!
//! Runner-specific machinery (`NativeRunner`, prompt building, `/context/`,
//! and lifecycle hooks) lives in `native`, `hooks`, `invocation`, `shell`, and
//! `sink`; plugin grants live in `plugins`; the runner trait lives in `runner`.

use super::*;

mod external;
mod hooks;
mod invocation;
mod native;
mod plugins;
mod runner;
mod shell;
mod sink;
#[cfg(test)]
mod tests;

pub use external::PLAN9_RUNNER_GUIDE;
use hooks::PreparedBins;
pub(crate) use invocation::agent_base_directory;
use invocation::execution_failed;
pub(super) use plugins::*;
pub(super) use runner::RunnerRegistry;
use runner::{ExtraTool, RunnerTurn};
#[cfg(test)]
pub(super) use shell::VmShellRunner;
pub(crate) use sink::AgentEventSink;

/// Carries one claimed agent invocation outside the Dispatch actor.
#[derive(Clone, Debug)]
pub(super) struct AgentTask {
    pub queue_item_id: String,
    pub project_root: PathBuf,
    pub invocation: InvocationContext,
    pub history: Arc<timeline::SessionHistory>,
    pub agent: AgentSpec,
    pub agent_assets: crate::project_revision::AgentAssets,
    pub event: Event,
    pub session_id: String,
    pub run_id: String,
    pub retry_policy: RetryPolicy,
    pub event_schemas: BTreeMap<String, Option<Map<String, Value>>>,
    pub event_sink: Option<AgentEventSink>,
    pub plugins: Option<Arc<LazyPluginService>>,
    /// The policies the task's revision pinned for this agent, outermost
    /// first: the project's, then the agent's own. Every plugin tool call
    /// of the task must pass each of them.
    pub policies: Vec<crate::project_revision::PolicySources>,
    /// The `ansi.toml` the task's revision loaded, which model profiles come
    /// from; `None` for a revision that did not keep it.
    pub project_config: Option<String>,
    /// Workspace paths the session's shell mounts read-only.
    pub read_only: Vec<String>,
    /// The project revision the task runs under, named to plugin servers.
    pub revision_id: Option<String>,
}

pub use ansi_session::AgentProgress;
/// Reports one agent-execution failure before Dispatch selects a retry.
#[derive(Clone, Debug)]
pub(super) struct AgentExecutionError {
    pub(super) detail: String,
    pub(super) code: AttemptFailureCode,
}

impl AgentExecutionError {
    pub(super) fn new(detail: impl Into<String>, code: AttemptFailureCode) -> Self {
        Self {
            detail: detail.into(),
            code,
        }
    }
}

/// Returns a terminal proposal from one external agent execution.
#[derive(Clone, Debug)]
pub(super) enum AgentExecution {
    Completed(AttemptCompletion),
    Failed(AgentExecutionError),
}

pub(super) type AgentRunner =
    dyn Fn(AgentTask, CancellationToken) -> AgentExecution + Send + Sync + 'static;

/// Prepares the shared 9P session namespace and dispatches turns to the
/// configured [`runner::SessionRunner`].
#[derive(Clone)]
pub(super) struct AgentExecutor {
    pub(super) _terminal: Option<Arc<crate::terminal::Server>>,
    pub(super) database: PathBuf,
    pub(super) readers: Arc<crate::journal_read::SharedReaders>,
    pub(super) environment: Arc<crate::environment::Environment>,
    pub(super) runners: RunnerRegistry,
}

impl AgentExecutor {
    pub(super) fn execute(
        &self,
        task: AgentTask,
        cancellation: CancellationToken,
    ) -> AgentExecution {
        match self.run_to_completion(&task, &cancellation) {
            Ok(completion) => AgentExecution::Completed(completion),
            Err(error) => AgentExecution::Failed(error),
        }
    }

    fn run_to_completion(
        &self,
        task: &AgentTask,
        cancellation: &CancellationToken,
    ) -> Result<AttemptCompletion, AgentExecutionError> {
        let runner = Arc::clone(self.runners.resolve(task.agent.runner_kind())?);
        let capabilities = runner.capabilities();
        let base_directory = task.invocation.cwd().to_path_buf();

        self.environment
            .configure_context(&task.session_id, capabilities.context_vm)
            .map_err(|error| {
                execution_failed(format!("cannot configure /context namespace: {error}"))
            })?;
        self.environment
            .configure_read_only(&task.session_id, &task.read_only)
            .map_err(|error| {
                execution_failed(format!("cannot configure the read-only workspace: {error}"))
            })?;
        let prepared_turn = runner.prepare_turn(task)?;
        self.mount_tools(task, prepared_turn.extra_tools)?;

        let queue_item_id = task
            .queue_item_id
            .parse::<QueueItemId>()
            .map_err(|error| execution_failed(error.to_string()))?;
        let event_config = crate::services::events::EventRunConfig {
            queue_item_id,
            agent_slug: task.agent.slug.clone(),
            session_id: task.session_id.clone(),
            trigger: task.event.clone(),
            publishable: task.event_schemas.clone(),
            allow_publish: !matches!(task.invocation, InvocationContext::Delegated { .. }),
            children: Some({
                let readers = Arc::clone(&self.readers);
                let session = task.session_id.clone();
                crate::services::events::ChildResolver::new(move || {
                    readers
                        .read(|dispatch| crate::services::events::child_states(dispatch, &session))
                })
            }),
            mail: Some({
                let readers = Arc::clone(&self.readers);
                let session = task.session_id.clone();
                crate::services::mailbox::MailReader::new(move |staged, removed, limit| {
                    readers.read(|dispatch| {
                        crate::services::mailbox::read_mail(
                            dispatch, &session, staged, removed, limit,
                        )
                    })
                })
            }),
        };
        self.environment
            .begin_events(&task.session_id, event_config)
            .map_err(|error| {
                execution_failed(format!("cannot mount /events namespace: {error}"))
            })?;

        let skill_catalog = crate::skills::discover_skills_with_private_roots(
            &task.project_root,
            &task.agent_assets.skill_roots,
        );
        let mounted_skills =
            match crate::skills::collect_mounted_skills_from_catalog(&task.agent, &skill_catalog) {
                Ok(skills) => skills,
                Err(error) => {
                    let _cleared = self.environment.clear_events(&task.session_id);
                    return Err(execution_failed(error));
                }
            };
        if let Err(error) = self
            .environment
            .configure_skills(&task.session_id, mounted_skills)
        {
            let _cleared = self.environment.clear_events(&task.session_id);
            return Err(execution_failed(format!(
                "cannot mount /skills namespace: {error}"
            )));
        }
        let prepared_bins = match PreparedBins::prepare(
            &self.environment,
            &task.session_id,
            &task.agent,
            &skill_catalog,
            &task.agent_assets,
        ) {
            Ok(bins) => bins,
            Err(error) => {
                let _cleared = self.environment.clear_events(&task.session_id);
                return Err(execution_failed(error));
            }
        };
        let mounted_agents = crate::services::agent_mounts::build_agent_mounts(
            &task.agent.mounts,
            &task.project_root,
            Arc::clone(&self.readers),
        );
        if let Err(error) = self
            .environment
            .configure_agent_mounts(&task.session_id, mounted_agents)
        {
            let _cleared = self.environment.clear_events(&task.session_id);
            return Err(execution_failed(format!(
                "cannot mount /agents resources: {error}"
            )));
        }

        let mounted_tools = self
            .environment
            .mounted_tool_groups(&task.session_id)
            .unwrap_or_default();
        let prompt = invocation::TurnPrompt::prepare(task, &mounted_tools, &skill_catalog);
        let turn = RunnerTurn {
            task,
            readers: &self.readers,
            environment: &self.environment,
            workspace: &base_directory,
            path_prelude: prepared_bins.path_prelude(),
            prompt: &prompt,
            resolved_model: prepared_turn.resolved_model.as_ref(),
            cancellation,
        };
        let outcome = match runner.run_turn(&turn) {
            Ok(outcome) => outcome,
            Err(error) => {
                drop(prepared_bins);
                let _cleared = self.environment.clear_events(&task.session_id);
                return Err(error);
            }
        };
        drop(prepared_bins);
        if outcome.cancelled {
            let _cleared = self.environment.clear_events(&task.session_id);
            return Ok(outcome.completion);
        }

        let mut staged_controls = self
            .environment
            .take_staged_events(&task.session_id)
            .map_err(|error| execution_failed(format!("cannot read staged events: {error}")))?;
        if let Some(output_spec) = &task.agent.output
            && let Some(event_type) = &output_spec.event
            && let Some(structured) = &outcome.structured_output
        {
            let payload = match structured {
                Value::Object(map) => map.clone(),
                other => {
                    let mut map = Map::new();
                    map.insert("value".to_owned(), other.clone());
                    map
                }
            };
            let next_pos = staged_controls
                .iter()
                .map(ansi_dispatch::AttemptControl::position)
                .max()
                .map_or(0, |max| max.saturating_add(1));
            let queue_item_id = task
                .queue_item_id
                .parse::<QueueItemId>()
                .map_err(|error| execution_failed(error.to_string()))?;
            let handle = ansi_dispatch::publish_event_handle(&queue_item_id, next_pos);
            staged_controls.push(ansi_dispatch::AttemptControl::publish(
                handle.to_string(),
                event_type.clone(),
                payload,
                None,
                next_pos,
            ));
        }
        Ok(attach_staged_controls(outcome.completion, staged_controls))
    }

    fn mount_tools(
        &self,
        task: &AgentTask,
        extra_tools: Vec<ExtraTool>,
    ) -> Result<(), AgentExecutionError> {
        let root_session = match &task.invocation {
            InvocationContext::Delegated { child, .. } => Some(child.root_session.clone()),
            InvocationContext::Standalone { .. } | InvocationContext::Shell { .. } => None,
        };
        let context = crate::services::Context::with_runtime(
            task.session_id.clone(),
            task.run_id.clone(),
            self.database.clone(),
            task.event_sink.clone(),
            Arc::clone(&self.readers),
        )
        .with_caller(
            Some(task.agent.slug.clone()),
            task.revision_id.clone(),
            root_session,
        );
        self.environment
            .configure_mcp(context.clone(), Vec::new())
            .and_then(|()| {
                self.environment
                    .configure_tool("web", "search", context.clone(), None)
            })
            .map_err(|error| execution_failed(error.to_string()))?;

        for extra in extra_tools {
            self.environment
                .configure_tool(&extra.group, &extra.name, context.clone(), extra.operation)
                .map_err(|error| execution_failed(error.to_string()))?;
        }

        let plugins = discover_agent_plugins(task).map_err(execution_failed)?;
        let discovered = match &plugins {
            Some(plugins) => plugins
                .service
                .discover_governed_tools(
                    &plugins.grants,
                    ansi_plugin::Source::Model,
                    Some(&task.project_root),
                    &task.policies,
                )
                .map_err(|error| execution_failed(format!("cannot mount MCP tools: {error}")))?,
            None => crate::plugins::DiscoveredPlugins::default(),
        };
        self.environment
            .configure_mcp_with_unavailable(context, discovered.tools, discovered.unavailable)
            .map_err(|error| execution_failed(format!("cannot mount MCP tools: {error}")))
    }
}

fn attach_staged_controls(
    base_completion: AttemptCompletion,
    staged_controls: Vec<ansi_dispatch::AttemptControl>,
) -> AttemptCompletion {
    let metadata = base_completion.metadata().clone();
    let mut controls = base_completion.controls().to_vec();
    let offset = controls
        .iter()
        .map(ansi_dispatch::AttemptControl::position)
        .max()
        .map_or(0, |max| max.saturating_add(1));
    for control in staged_controls {
        let rebased = match control {
            ansi_dispatch::AttemptControl::Publish {
                handle,
                event_type,
                payload,
                at,
                position,
            } => ansi_dispatch::AttemptControl::publish(
                handle,
                event_type,
                payload,
                at,
                position.saturating_add(offset),
            ),
            ansi_dispatch::AttemptControl::Wait {
                handle,
                arms,
                mode,
                deadline,
                position,
            } => ansi_dispatch::AttemptControl::wait_set(
                handle,
                arms,
                mode,
                deadline,
                position.saturating_add(offset),
            ),
            ansi_dispatch::AttemptControl::Cancel {
                handle,
                reason,
                source_agent_id,
                source_session_id,
                position,
            } => ansi_dispatch::AttemptControl::cancel(
                handle,
                reason,
                source_agent_id,
                source_session_id,
                position.saturating_add(offset),
            ),
            ansi_dispatch::AttemptControl::Watch {
                handle,
                arm,
                position,
            } => ansi_dispatch::AttemptControl::watch(handle, arm, position.saturating_add(offset)),
            ansi_dispatch::AttemptControl::Unwatch { handle, position } => {
                ansi_dispatch::AttemptControl::unwatch(handle, position.saturating_add(offset))
            }
            ansi_dispatch::AttemptControl::Ack {
                event_ids,
                through,
                position,
            } => ansi_dispatch::AttemptControl::ack(
                event_ids,
                through,
                position.saturating_add(offset),
            ),
        };
        controls.push(rebased);
    }
    AttemptCompletion::new(
        base_completion.finished_at(),
        base_completion.disposition(),
        metadata,
        controls,
    )
}

pub(super) fn built_in_agent_runner(
    database: &Path,
    readers: Arc<crate::journal_read::SharedReaders>,
    namespace: Arc<crate::services::namespace::Namespace>,
) -> Result<(Arc<AgentRunner>, Arc<crate::environment::Environment>), RuntimeError> {
    let database = std::path::absolute(database).map_err(|error| {
        RuntimeError::new(format!("cannot resolve the runtime database: {error}"))
    })?;
    let environment = crate::environment::Environment::from_environment(namespace)
        .map_err(|error| RuntimeError::new(format!("cannot configure shell backend: {error}")))?;
    let terminal = Arc::new(crate::terminal::Server::start(
        Arc::downgrade(&environment),
        &database,
    )?);
    let mounted = Arc::clone(&environment);
    let executor = AgentExecutor {
        _terminal: Some(terminal),
        database,
        readers,
        environment,
        runners: RunnerRegistry::with_defaults(),
    };
    Ok((
        Arc::new(move |task, cancellation| executor.execute(task, cancellation)),
        mounted,
    ))
}
