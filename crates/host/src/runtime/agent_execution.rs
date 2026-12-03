//! Runs one claimed agent invocation outside the actor: its model gateway,
//! its shell with plugin leases, and the sinks that journal what it does.
//! The shell lives in `shell`, plugin grants in `plugins`, actor sinks in
//! `sink`, invocation setup in `invocation`, and lifecycle hooks in `hooks`.

use super::*;

mod hooks;
mod invocation;
mod plugins;
mod shell;
mod sink;

use hooks::*;
pub(crate) use invocation::agent_base_directory;
use invocation::*;
pub(super) use plugins::*;
pub(super) use shell::*;
pub(crate) use sink::AgentEventSink;
pub(super) use sink::{
    RuntimeAgentObserver, RuntimeContextStateProvider, RuntimeDraftRecorder, RuntimeModelGateway,
    RuntimeSteerInbox,
};

/// Carries one claimed agent invocation outside the Dispatch actor.
#[derive(Clone, Debug)]
pub(super) struct AgentTask {
    pub queue_item_id: String,
    pub project_root: PathBuf,
    pub invocation: InvocationContext,
    pub timeline: Vec<Map<String, Value>>,
    pub context_state: ansi_agent::ContextState,
    pub agent: AgentSpec,
    pub agent_assets: crate::project_revision::AgentAssets,
    pub event: Event,
    pub session_id: String,
    pub run_id: String,
    pub retry_policy: RetryPolicy,
    pub event_schemas: BTreeMap<String, Option<Map<String, Value>>>,
    pub event_sink: Option<AgentEventSink>,
    pub plugins: Option<Arc<LazyPluginService>>,
}

/// Reports one transient observation from an active agent run.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct AgentProgress {
    /// Durable queue item that owns this run.
    pub queue_item_id: String,
    /// Active agent slug.
    pub agent_slug: String,
    /// Resolved durable session.
    pub session_id: String,
    /// Active invocation run.
    pub run_id: String,
    /// Transient model observation.
    pub observation: ansi_agent::Observation,
}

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

/// Runs one agent with the built-in model gateway and native tools.
#[derive(Clone)]
pub(super) struct AgentExecutor {
    pub(super) _terminal: Option<Arc<crate::terminal::Server>>,
    pub(super) database: PathBuf,
    pub(super) environment: Arc<crate::environment::Environment>,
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
        let model = model::resolve(
            task.agent.model.as_ref(),
            &task.project_root,
            &task.session_id,
        )
        .map(|resolved| resolved.selection)
        .map_err(|error| {
            execution_failed(format!(
                "cannot resolve a model for agent {:?}: {error}",
                task.agent.slug
            ))
        })?;
        let base_directory = task.invocation.cwd().to_path_buf();
        let Some(workspace_utf8) = base_directory.to_str() else {
            return Err(execution_failed(
                "the agent base directory is not valid UTF-8",
            ));
        };
        let mut gateway = model_gateway(task, &model)?;
        let capabilities = vec![ansi_agent::bash_capability()];
        let web_search = web_search_config(task, &model)?;
        let invocation = agent_invocation(task, model, workspace_utf8)?;
        let Ok(runtime) = crate::io_runtime::io_runtime() else {
            return Err(execution_failed("the native agent runtime cannot start"));
        };
        self.mount_tools(task, web_search)?;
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
        };
        self.environment
            .begin_events(&task.session_id, event_config)
            .map_err(|error| {
                execution_failed(format!("cannot mount /events namespace: {error}"))
            })?;
        let context_meta = crate::services::context::ContextRunMeta {
            run_id: Some(task.run_id.clone()),
            turn_id: task.event.turn_id.clone(),
        };
        if let Err(error) = self.environment.begin_context(
            &task.session_id,
            task.context_state.clone(),
            context_meta,
        ) {
            let _cleared = self.environment.clear_events(&task.session_id);
            return Err(execution_failed(format!(
                "cannot initialize /context namespace: {error}"
            )));
        }
        let mounted_skills = match crate::skills::collect_mounted_skills(
            &task.agent,
            &task.project_root,
            &task.agent_assets.skill_roots,
        ) {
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
            &task.project_root,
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
            Arc::new(crate::journal_read::SharedReaders::new(
                self.database.clone(),
            )),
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
        let prepared_hooks = match PreparedHooks::load(&task.agent_assets) {
            Ok(hooks) => hooks,
            Err(error) => {
                let _cleared = self.environment.clear_events(&task.session_id);
                return Err(execution_failed(error));
            }
        };

        let path_prelude = prepared_bins.path_prelude().map(str::to_owned);
        let commands = VmShellRunner {
            environment: Arc::clone(&self.environment),
            session: task.session_id.clone(),
            run: task.run_id.clone(),
            sink: task.event_sink.clone(),
            workspace: base_directory.clone(),
            path_prelude: path_prelude.clone(),
        };
        let bash_limits = agent_bash_limits(&task.agent);
        let hook_timeout = hook_timeout(bash_limits.default_timeout_seconds);
        let command_hooks = VmCommandHooks {
            environment: Arc::clone(&self.environment),
            session: task.session_id.clone(),
            workspace: base_directory.clone(),
            agent_slug: task.agent.slug.clone(),
            pre_command: prepared_hooks.pre_command,
            post_command: prepared_hooks.post_command,
            timeout: hook_timeout,
            path_prelude: path_prelude.clone(),
        };
        let mut executor = ansi_agent::ShellExecutor::new(commands)
            .with_limits(bash_limits)
            .with_hooks(command_hooks);
        let mut observer = RuntimeAgentObserver::new(task, Arc::clone(&self.environment));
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
            environment: Arc::clone(&self.environment),
            session: task.session_id.clone(),
            workspace: base_directory,
            agent_slug: task.agent.slug.clone(),
            scripts: prepared_hooks.pre_finish,
            timeout: hook_timeout,
            path_prelude,
        };
        let mut context_provider =
            RuntimeContextStateProvider::new(&task.session_id, Arc::clone(&self.environment));
        let mut steer_inbox =
            RuntimeSteerInbox::new(task.session_id.clone(), task.event_sink.clone());
        let runner = ansi_agent::AgentRunner::new(
            &capabilities,
            &mut gateway,
            &mut executor,
            &mut observer,
            &mut recorder,
            &mut ids,
            cancellation,
            &clock,
        )
        .with_context_state_provider(&mut context_provider)
        .with_steer_inbox(&mut steer_inbox);
        let runner = if has_pre_finish {
            runner.with_pre_finish_check(&mut pre_finish, pre_finish_retries)
        } else {
            runner
        };
        let result = runtime
            .block_on(runner.run(&invocation))
            .map_err(|error| error.to_string());
        drop(prepared_bins);
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let _cleared = self.environment.clear_events(&task.session_id);
                return Err(execution_failed(error));
            }
        };
        if ansi_agent::AbortSignal::reason(cancellation).is_some() {
            let _cleared = self.environment.clear_events(&task.session_id);
            return attempt_completion(format_timestamp_now(), &result)
                .map_err(|error| execution_failed(error.to_string()));
        }
        let mut staged_controls = self
            .environment
            .take_staged_events(&task.session_id)
            .map_err(|error| execution_failed(format!("cannot read staged events: {error}")))?;
        if let Some(output_spec) = &task.agent.output
            && let Some(event_type) = &output_spec.event
            && let Some(structured) = &result.structured_output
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
        finalize_completion(&result, staged_controls)
    }

    fn mount_tools(
        &self,
        task: &AgentTask,
        web_search: Option<ansi_agent::WebSearchConfig>,
    ) -> Result<(), AgentExecutionError> {
        let context = crate::services::Context {
            session: task.session_id.clone(),
            run: task.run_id.clone(),
            database: self.database.clone(),
            sink: task.event_sink.clone(),
        };
        let operation = web_search.map(|config| {
            Arc::new(crate::services::web::WebSearch::new(config))
                as Arc<dyn crate::services::Operation>
        });
        self.environment
            .configure_mcp(context.clone(), Vec::new())
            .and_then(|()| {
                self.environment
                    .configure_tool("web", "search", context.clone(), operation)
            })
            .map_err(|error| execution_failed(error.to_string()))?;

        let plugins = plugin_lease_request(task, None, &self.database).map_err(execution_failed)?;
        let tools = match &plugins {
            Some((service, request)) => {
                service
                    .filesystem_tools(&request.grants, request.source)
                    .map_err(|error| execution_failed(format!("cannot mount MCP tools: {error}")))?
            }
            None => Vec::new(),
        };
        self.environment
            .configure_mcp(context, tools)
            .map_err(|error| execution_failed(format!("cannot mount MCP tools: {error}")))
    }
}

fn finalize_completion(
    result: &ansi_agent::AgentRunResult,
    staged_controls: Vec<ansi_dispatch::AttemptControl>,
) -> Result<AttemptCompletion, AgentExecutionError> {
    let base_completion = attempt_completion(format_timestamp_now(), result)
        .map_err(|error| execution_failed(error.to_string()))?;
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
                event_type,
                fields,
                deadline,
                position,
            } => ansi_dispatch::AttemptControl::wait(
                handle,
                event_type,
                fields,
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
        };
        controls.push(rebased);
    }
    Ok(AttemptCompletion::new(
        base_completion.finished_at(),
        base_completion.disposition(),
        metadata,
        controls,
    ))
}

pub(super) fn built_in_agent_runner(
    database: &Path,
) -> Result<(Arc<AgentRunner>, Arc<crate::environment::Environment>), RuntimeError> {
    let database = std::path::absolute(database).map_err(|error| {
        RuntimeError::new(format!("cannot resolve the runtime database: {error}"))
    })?;
    let environment = crate::environment::Environment::from_environment(&database)
        .map_err(|error| RuntimeError::new(format!("cannot configure shell backend: {error}")))?;
    let terminal = Arc::new(crate::terminal::Server::start(
        Arc::downgrade(&environment),
        &database,
    )?);
    let mounted = Arc::clone(&environment);
    let executor = AgentExecutor {
        _terminal: Some(terminal),
        database,
        environment,
    };
    Ok((
        Arc::new(move |task, cancellation| executor.execute(task, cancellation)),
        mounted,
    ))
}
