//! Projects configuration into native agent invocations.

use std::fmt;
use std::path::{Path, PathBuf};

use ansi_agent::{AgentInvocation, PromptEnvironment, PromptTransform};
use ansi_manifest::{
    ExecutionManifest, ExecutionManifestId, ImplementationFingerprint, ProjectManifest,
    ProjectRevisionId, verify_execution_manifest,
};
use serde_json::{Map, Value};

/// Classifies a failure while projecting verified authoring data for execution.
///
/// # Examples
///
/// ```
/// let kind = ansi_host::PrepareAgentErrorKind::DuplicateToolName;
/// assert_eq!(kind.reason(), "duplicate_tool_name");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrepareAgentErrorKind {
    /// A project or execution manifest fails verification or projection.
    InvalidManifest,
    /// An authored capability cannot become a native capability declaration.
    InvalidCapability,
    /// Two capabilities resolve to the same model-facing name.
    DuplicateToolName,
    /// A home-relative authored directory has no explicit home directory.
    MissingHomeDirectory,
    /// A resolved execution directory cannot be represented as UTF-8.
    NonUtf8Directory,
}

impl PrepareAgentErrorKind {
    /// Returns a stable machine-readable reason.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(
    ///     ansi_host::PrepareAgentErrorKind::MissingHomeDirectory.reason(),
    ///     "missing_home_directory",
    /// );
    /// ```
    pub fn reason(self) -> &'static str {
        match self {
            PrepareAgentErrorKind::InvalidManifest => "invalid_manifest",
            PrepareAgentErrorKind::InvalidCapability => "invalid_capability",
            PrepareAgentErrorKind::DuplicateToolName => "duplicate_tool_name",
            PrepareAgentErrorKind::MissingHomeDirectory => "missing_home_directory",
            PrepareAgentErrorKind::NonUtf8Directory => "non_utf8_directory",
        }
    }
}

/// Reports a pure authored-agent preparation failure.
///
/// # Examples
///
/// ```
/// # fn inspect(error: &ansi_host::PrepareAgentError) {
/// assert!(!error.detail().is_empty());
/// let _kind = error.kind();
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrepareAgentError {
    kind: PrepareAgentErrorKind,
    detail: String,
}

impl PrepareAgentError {
    fn new(kind: PrepareAgentErrorKind, detail: impl Into<String>) -> Self {
        PrepareAgentError {
            kind,
            detail: detail.into(),
        }
    }

    /// Returns the stable failure class.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn inspect(error: &ansi_host::PrepareAgentError) {
    /// let _kind: ansi_host::PrepareAgentErrorKind = error.kind();
    /// # }
    /// ```
    pub fn kind(&self) -> PrepareAgentErrorKind {
        self.kind
    }

    /// Returns the human-readable failure detail.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn inspect(error: &ansi_host::PrepareAgentError) {
    /// let _detail: &str = error.detail();
    /// # }
    /// ```
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for PrepareAgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.kind.reason(), self.detail)
    }
}

impl std::error::Error for PrepareAgentError {}

/// Selects the executor provider and immutable authored configuration.
///
/// # Examples
///
/// ```
/// # fn inspect(selection: &ansi_host::ExecutorSelection) {
/// assert!(!selection.provider_id.is_empty());
/// let _config: &serde_json::Map<String, serde_json::Value> = &selection.config;
/// # }
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct ExecutorSelection {
    /// Names the selected executor provider.
    pub provider_id: String,
    /// Identifies the selected provider implementation.
    pub implementation: ImplementationFingerprint,
    /// Carries the agent's provider-specific configuration.
    pub config: Map<String, Value>,
}

/// Supplies values that vary for each invocation of one prepared agent.
///
/// # Examples
///
/// ```
/// # fn set_objective(mut inputs: ansi_host::InvocationInputs) {
/// inputs.objective = "Handle this event.".to_owned();
/// # }
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct InvocationInputs {
    /// States the objective already rendered for this triggering event.
    pub objective: String,
    /// Carries the prior normalized event timeline.
    pub timeline: Vec<Map<String, Value>>,
    /// Adds caller-owned project context.
    pub context: String,
    /// Supplies the directory containing the authored project.
    pub project_directory: PathBuf,
    /// Supplies the home directory used for exact `~` and `~/` expansion.
    pub home_directory: Option<PathBuf>,
    /// Overrides the authored execution directory for this invocation.
    pub base_directory_override: Option<PathBuf>,
    /// Supplies the ISO calendar date shown to the model.
    pub calendar_date: String,
    /// Associates provider transport state with a model session.
    pub model_session_id: Option<String>,
    /// Bounds model calls while allowing a final pending tool batch.
    pub max_model_calls: usize,
    /// Supplies the model-facing output-token budget.
    pub max_tokens: u64,
    /// Supplies an optional sampling temperature override.
    pub temperature: Option<f64>,
    /// Overrides the default historical timeline tail limit when set.
    pub timeline_tail_limit: Option<usize>,
    /// Selects the model's tool behavior.
    pub tool_choice: Value,
    /// Stabilizes side-effect identities across retries.
    pub effect_scope: Option<String>,
    /// Enables retry-stable control handles for a queue item.
    pub source_queue_item_id: Option<String>,
    /// Associates cancellation requests with the triggering session.
    pub source_session_id: Option<String>,
    /// Names the causal parent of the first model proposal.
    pub caused_by: Option<String>,
    /// Names the producer on model, tool, and turn drafts.
    pub event_source: String,
    /// Associates every emitted draft with one session.
    pub session_id: Option<String>,
    /// Associates every emitted draft with one run.
    pub run_id: Option<String>,
    /// Associates every emitted draft with one turn.
    pub turn_id: Option<String>,
    /// Selects deterministic prompt compaction behavior.
    pub prompt_transform: PromptTransform,
    /// Reports the caller's context threshold to budget queries.
    pub compaction_threshold_tokens: Option<usize>,
    /// Stops the run at this caller-defined clock value.
    pub deadline_ms: Option<i64>,
}

/// Holds one verified, immutable authored projection for repeated invocations.
///
/// # Examples
///
/// ```
/// # fn inspect(agent: &ansi_host::PreparedAgent) {
/// assert!(!agent.agent_slug().is_empty());
/// # }
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedAgent {
    execution_manifest_id: ExecutionManifestId,
    project_revision_id: ProjectRevisionId,
    agent_slug: String,
    agent_description: String,
    model_name: Option<String>,
    model_url: Option<String>,
    model_api: String,
    thinking: Option<String>,
    publishable_events: Map<String, Value>,
    executor_selection: ExecutorSelection,
    authored_base_directory: Option<PathBuf>,
}

impl PreparedAgent {
    /// Returns the verified execution-manifest identity.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn inspect(agent: &ansi_host::PreparedAgent) {
    /// let _id: ansi_manifest::ExecutionManifestId = agent.execution_manifest_id();
    /// # }
    /// ```
    pub fn execution_manifest_id(&self) -> ExecutionManifestId {
        self.execution_manifest_id
    }

    /// Returns the verified project-revision identity.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn inspect(agent: &ansi_host::PreparedAgent) {
    /// let _id: ansi_manifest::ProjectRevisionId = agent.project_revision_id();
    /// # }
    /// ```
    pub fn project_revision_id(&self) -> ProjectRevisionId {
        self.project_revision_id
    }

    /// Returns the authored agent slug.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn inspect(agent: &ansi_host::PreparedAgent) {
    /// let _slug: &str = agent.agent_slug();
    /// # }
    /// ```
    pub fn agent_slug(&self) -> &str {
        &self.agent_slug
    }

    /// Returns the authored agent description used as the base system prompt.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn inspect(agent: &ansi_host::PreparedAgent) {
    /// let _description: &str = agent.agent_description();
    /// # }
    /// ```
    pub fn agent_description(&self) -> &str {
        &self.agent_description
    }

    /// Returns the selected executor provider and authored configuration.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn inspect(agent: &ansi_host::PreparedAgent) {
    /// let _selection: &ansi_host::ExecutorSelection = agent.executor_selection();
    /// # }
    /// ```
    pub fn executor_selection(&self) -> &ExecutorSelection {
        &self.executor_selection
    }

    /// Constructs one portable agent invocation from explicit per-run inputs.
    ///
    /// # Errors
    ///
    /// Returns [`PrepareAgentError`] when a home-relative directory has no
    /// supplied home or the resolved directory is not valid UTF-8.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn invoke(
    /// #     agent: &ansi_host::PreparedAgent,
    /// #     inputs: ansi_host::InvocationInputs,
    /// # ) -> Result<(), ansi_host::PrepareAgentError> {
    /// let invocation = agent.invocation(inputs)?;
    /// assert_eq!(invocation.source_agent_id.as_deref(), Some(agent.agent_slug()));
    /// # Ok(())
    /// # }
    /// ```
    pub fn invocation(
        &self,
        inputs: InvocationInputs,
    ) -> Result<AgentInvocation, PrepareAgentError> {
        InvocationProfile {
            agent_slug: self.agent_slug.clone(),
            agent_description: self.agent_description.clone(),
            model_name: self.model_name.clone(),
            model_url: self.model_url.clone(),
            model_api: self.model_api.clone(),
            thinking: self.thinking.clone(),
            publishable_events: self.publishable_events.clone(),
            authored_base_directory: self.authored_base_directory.clone(),
            runtime_controls: ansi_agent::RuntimeControls::Enabled,
            working_directory: None,
        }
        .invocation(inputs)
    }
}

/// Verifies and projects one authored execution manifest for repeated runs.
///
/// # Errors
///
/// Returns [`PrepareAgentError`] when the manifests fail verification, a
/// capability cannot be projected, or model-facing tool names collide.
///
/// # Examples
///
/// ```
/// # fn prepare(
/// #     project: &ansi_manifest::ProjectManifest,
/// #     execution: &ansi_manifest::ExecutionManifest,
/// # ) -> Result<(), ansi_host::PrepareAgentError> {
/// let agent = ansi_host::prepare_agent(project, execution)?;
/// assert_eq!(agent.execution_manifest_id(), execution.id);
/// # Ok(())
/// # }
/// ```
pub fn prepare_agent(
    project: &ProjectManifest,
    execution: &ExecutionManifest,
) -> Result<PreparedAgent, PrepareAgentError> {
    verify_execution_manifest(execution, project).map_err(|error| {
        PrepareAgentError::new(PrepareAgentErrorKind::InvalidManifest, error.to_string())
    })?;
    let (model_name, model_url) = resolved_model_endpoint(execution);
    let (model_api, thinking) = resolved_model_contract(execution);
    let publishable_events = publishable_events(execution)?;
    Ok(PreparedAgent {
        execution_manifest_id: execution.id,
        project_revision_id: execution.project_revision,
        agent_slug: execution.agent.slug.clone(),
        agent_description: execution.agent.description.clone(),
        model_name,
        model_url,
        model_api,
        thinking,
        publishable_events,
        executor_selection: ExecutorSelection {
            provider_id: execution.executor_provider.id.clone(),
            implementation: execution.executor_provider.implementation.clone(),
            config: execution.agent.executor.config.clone(),
        },
        authored_base_directory: execution.agent.base_dir.clone(),
    })
}

fn resolved_model_endpoint(execution: &ExecutionManifest) -> (Option<String>, Option<String>) {
    let project = &execution.model;
    let model_name = project.as_ref().map(|project| project.model.clone());
    let model_url = project.as_ref().map(|project| project.url.clone());
    (model_name, model_url)
}

fn resolved_model_contract(execution: &ExecutionManifest) -> (String, Option<String>) {
    let Some(model) = &execution.model else {
        return ("chat-completions".to_owned(), None);
    };
    (model.api.clone(), model.thinking.clone())
}

fn publishable_events(
    execution: &ExecutionManifest,
) -> Result<Map<String, Value>, PrepareAgentError> {
    let mut publishable = Map::new();
    for event_type in &execution.agent.publishes {
        let Some(schema) = execution.events.schema(event_type) else {
            return Err(PrepareAgentError::new(
                PrepareAgentErrorKind::InvalidManifest,
                format!("verified execution manifest omits event {event_type:?}"),
            ));
        };
        let schema = match schema {
            Some(schema) => Value::Object(schema.clone()),
            None => Value::Null,
        };
        publishable.insert(event_type.clone(), schema);
    }
    Ok(publishable)
}

fn resolve_base_directory(
    project_directory: &Path,
    home_directory: Option<&Path>,
    override_directory: Option<PathBuf>,
    authored_directory: Option<&Path>,
) -> Result<String, PrepareAgentError> {
    let directory = if let Some(directory) = override_directory {
        directory
    } else if let Some(directory) = authored_directory {
        resolve_authored_directory(project_directory, home_directory, directory)?
    } else {
        project_directory.to_path_buf()
    };
    let Some(directory) = directory.to_str() else {
        return Err(PrepareAgentError::new(
            PrepareAgentErrorKind::NonUtf8Directory,
            "resolved base directory must be valid UTF-8",
        ));
    };
    Ok(directory.to_owned())
}

fn resolve_authored_directory(
    project_directory: &Path,
    home_directory: Option<&Path>,
    authored_directory: &Path,
) -> Result<PathBuf, PrepareAgentError> {
    if authored_directory.is_absolute() {
        return Ok(authored_directory.to_path_buf());
    }
    let Some(directory) = authored_directory.to_str() else {
        return Err(PrepareAgentError::new(
            PrepareAgentErrorKind::NonUtf8Directory,
            "authored base directory must be valid UTF-8",
        ));
    };
    if directory == "~" || directory.starts_with("~/") {
        let Some(home_directory) = home_directory else {
            return Err(PrepareAgentError::new(
                PrepareAgentErrorKind::MissingHomeDirectory,
                "home-relative base directory requires an explicit home directory",
            ));
        };
        if directory == "~" {
            return Ok(home_directory.to_path_buf());
        }
        return Ok(home_directory.join(&directory[2..]));
    }
    Ok(project_directory.join(authored_directory))
}

pub(crate) struct InvocationProfile {
    pub(crate) agent_slug: String,
    pub(crate) agent_description: String,
    pub(crate) model_name: Option<String>,
    pub(crate) model_url: Option<String>,
    pub(crate) model_api: String,
    pub(crate) thinking: Option<String>,
    pub(crate) publishable_events: Map<String, Value>,
    pub(crate) authored_base_directory: Option<PathBuf>,
    pub(crate) runtime_controls: ansi_agent::RuntimeControls,
    pub(crate) working_directory: Option<String>,
}

impl InvocationProfile {
    pub(crate) fn invocation(
        self,
        inputs: InvocationInputs,
    ) -> Result<AgentInvocation, PrepareAgentError> {
        let InvocationInputs {
            objective,
            timeline,
            context,
            project_directory,
            home_directory,
            base_directory_override,
            calendar_date,
            model_session_id,
            max_model_calls,
            max_tokens,
            temperature,
            timeline_tail_limit,
            tool_choice,
            effect_scope,
            source_queue_item_id,
            source_session_id,
            caused_by,
            event_source,
            session_id,
            run_id,
            turn_id,
            prompt_transform,
            compaction_threshold_tokens,
            deadline_ms,
        } = inputs;
        let base_directory = resolve_base_directory(
            &project_directory,
            home_directory.as_deref(),
            base_directory_override,
            self.authored_base_directory.as_deref(),
        )?;
        let allowed_capabilities = vec![ansi_agent::bash_capability().id];
        Ok(AgentInvocation {
            objective,
            timeline,
            context,
            system_prompt: Some(self.agent_description),
            allowed_capabilities,
            runtime_controls: self.runtime_controls,
            max_model_calls,
            model_name: self.model_name,
            model_url: self.model_url,
            model_api: Some(self.model_api),
            thinking: self.thinking,
            temperature,
            timeline_tail_limit,
            model_session_id,
            max_tokens,
            tool_choice,
            base_directory: Some(base_directory.clone()),
            effect_scope,
            source_queue_item_id,
            source_agent_id: Some(self.agent_slug),
            source_session_id,
            caused_by,
            event_source,
            session_id,
            run_id,
            turn_id,
            environment: PromptEnvironment {
                working_directory: self.working_directory.unwrap_or(base_directory),
                calendar_date,
            },
            prompt_transform,
            compaction_threshold_tokens,
            deadline_ms,
            publishable_events: self.publishable_events,
            output_schema: None,
        })
    }
}
