//! Statically composes a semantic world, extension capabilities, and model profiles.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::capability::CancellationToken;
#[cfg(feature = "http")]
use crate::capability::parallel::ParallelProvider;
use crate::capability::{
    Capability, CapabilityErrorCode, CapabilityExecutor, CapabilityOutcome, CapabilityProvider,
    ProviderSetupError, SessionContext, ToolContract, ToolId, ToolInvocation,
};
use crate::provider::conversation::ConversationError;
use crate::provider::model::ConversationModel;
use crate::runtime::agent::AgentEnvironment;
use crate::runtime::agent::CodingAgent;
use crate::runtime::context::PromptTransform;
use crate::semantic::action::Action;
use crate::semantic::observation::{
    ActionRejected, Observation, RejectionReason, WorkspaceObserved,
};
use crate::semantic::refs::WorkspaceRevision;
use crate::skill::{
    SkillCatalogSnapshot, SkillDiscoveryPolicy, SkillError, SkillSelector, discover_skills,
};
use crate::surface::presentation::{ModelSurface, SurfaceError};
use crate::surface::profile::ModelProfile;
use crate::world::filesystem::FilesystemProvider;
use crate::world::{WorkspaceRefresh, World, WorldError, WorldExecution, WorldProvider};

/// Reports an invalid composition, selection, or session setup.
#[derive(Debug)]
pub enum HarnessError {
    /// A provider registered an empty tool identity.
    EmptyToolId,
    /// Two providers registered the same tool contract.
    DuplicateToolContract {
        /// Stores the duplicated tool identity.
        tool: ToolId,
    },
    /// A tool contract did not contain an object-shaped parameter schema.
    InvalidToolContract {
        /// Stores the invalid tool identity.
        tool: ToolId,
    },
    /// A profile identity was empty.
    EmptyProfileIdentity,
    /// A profile prompt was empty.
    EmptySystemPrompt {
        /// Stores the invalid profile identity.
        identity: String,
    },
    /// A profile contained no presentation bindings.
    EmptyProfile {
        /// Stores the invalid profile identity.
        identity: String,
    },
    /// A profile surface could not be compiled.
    Profile {
        /// Stores the invalid profile identity.
        identity: String,
        /// Stores the surface compilation error.
        source: SurfaceError,
    },
    /// Two profiles have the same stable identity.
    DuplicateProfile {
        /// Stores the duplicated identity.
        identity: String,
    },
    /// No profiles were registered.
    NoProfiles,
    /// More than one profile exists and neither ansi nor the caller selected one.
    ProfileRequired {
        /// Stores the selectable profile identities.
        available: Vec<String>,
    },
    /// A default or caller selection names no compiled profile.
    UnknownProfile {
        /// Stores the unresolved selector.
        identity: String,
        /// Stores the selectable profile identities.
        available: Vec<String>,
    },
    /// The workspace or one provider could not initialize for a session.
    SessionSetup(ProviderSetupError),
    /// More than one semantic world provider was registered.
    MultipleWorlds,
    /// Skill discovery or selection failed during session setup.
    Skill(SkillError),
    /// A profile already owns a runtime-reserved skill tool name.
    SkillToolCollision {
        /// Stores the colliding model-visible tool name.
        name: String,
    },
    /// A prompt transformation was configured with a zero limit.
    InvalidPromptTransform {
        /// Stores the invalid policy name.
        policy: &'static str,
    },
}

impl fmt::Display for HarnessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyToolId => formatter.write_str("internal tool IDs cannot be empty"),
            Self::DuplicateToolContract { tool } => {
                write!(formatter, "duplicate tool contract {}", tool.as_str())
            }
            Self::InvalidToolContract { tool } => write!(
                formatter,
                "tool contract {} has a non-object parameter schema",
                tool.as_str()
            ),
            Self::EmptyProfileIdentity => formatter.write_str("profile identity cannot be empty"),
            Self::EmptySystemPrompt { identity } => {
                write!(formatter, "profile {identity} has an empty system prompt")
            }
            Self::EmptyProfile { identity } => {
                write!(formatter, "profile {identity} has no presentation bindings")
            }
            Self::Profile { identity, source } => {
                write!(formatter, "profile {identity} is invalid: {source}")
            }
            Self::DuplicateProfile { identity } => {
                write!(formatter, "duplicate profile {identity}")
            }
            Self::NoProfiles => formatter.write_str("ansi has no model profiles"),
            Self::ProfileRequired { available } => write!(
                formatter,
                "no default profile; select one of {} with SessionOptions::profile or register a default",
                available.join(", ")
            ),
            Self::UnknownProfile {
                identity,
                available,
            } => write!(
                formatter,
                "unknown profile {identity}; compiled profiles are {}",
                available.join(", ")
            ),
            Self::SessionSetup(error) => write!(formatter, "tool session setup failed: {error}"),
            Self::MultipleWorlds => {
                formatter.write_str("only one semantic world provider may be registered")
            }
            Self::Skill(error) => write!(formatter, "skill setup failed: {error}"),
            Self::SkillToolCollision { name } => {
                write!(
                    formatter,
                    "profile already defines runtime skill tool {name}"
                )
            }
            Self::InvalidPromptTransform { policy } => {
                write!(formatter, "{policy} prompt-transform limit must be nonzero")
            }
        }
    }
}

impl Error for HarnessError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Profile { source, .. } => Some(source),
            Self::SessionSetup(source) => Some(source),
            Self::Skill(source) => Some(source),
            Self::EmptyToolId
            | Self::DuplicateToolContract { .. }
            | Self::InvalidToolContract { .. }
            | Self::EmptyProfileIdentity
            | Self::EmptySystemPrompt { .. }
            | Self::EmptyProfile { .. }
            | Self::DuplicateProfile { .. }
            | Self::NoProfiles
            | Self::ProfileRequired { .. }
            | Self::UnknownProfile { .. }
            | Self::MultipleWorlds
            | Self::SkillToolCollision { .. }
            | Self::InvalidPromptTransform { .. } => None,
        }
    }
}

struct SingleCapabilityProvider {
    capability: Arc<dyn Capability>,
    contract: ToolContract,
}

impl CapabilityProvider for SingleCapabilityProvider {
    fn contracts(&self) -> Vec<ToolContract> {
        vec![self.contract.clone()]
    }

    fn start(
        &self,
        context: &SessionContext,
    ) -> Result<Box<dyn CapabilityExecutor>, ProviderSetupError> {
        Ok(Box::new(SingleCapabilityExecutor {
            tool_id: self.contract.id().clone(),
            capability: Arc::clone(&self.capability),
            context: context.clone(),
        }))
    }
}

struct SingleCapabilityExecutor {
    tool_id: ToolId,
    capability: Arc<dyn Capability>,
    context: SessionContext,
}

impl CapabilityExecutor for SingleCapabilityExecutor {
    fn execute(&mut self, invocation: ToolInvocation) -> CapabilityOutcome {
        if invocation.tool_id() != &self.tool_id {
            return CapabilityOutcome::error(
                CapabilityErrorCode::UnknownCapability,
                format!(
                    "capability executor does not own {}",
                    invocation.tool_id().as_str()
                ),
            );
        }
        let (_tool_id, arguments) = invocation.into_parts();
        self.capability.execute(&self.context, arguments)
    }
}

/// Per-session choices layered over one reusable [`Harness`].
///
/// # Examples
///
/// ```
/// use ansi::SessionOptions;
/// use ansi::skill::SkillSelector;
///
/// let options = SessionOptions::new()
///     .profile("pi")
///     .skills(SkillSelector::None)
///     .environment_discovery(false);
/// # let _ = options;
/// ```
#[derive(Clone, Debug, Default)]
pub struct SessionOptions {
    profile: Option<String>,
    skills: SkillSelector,
    skill_roots: Vec<PathBuf>,
    environment_discovery: Option<bool>,
}

impl SessionOptions {
    /// Starts from the harness defaults: its default profile, every discovered skill.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Selects a compiled profile by identity instead of the harness default.
    #[must_use]
    pub fn profile(mut self, identity: impl Into<String>) -> Self {
        self.profile = Some(identity.into());
        self
    }

    /// Selects which discovered skills the session may activate.
    #[must_use]
    pub fn skills(mut self, selector: SkillSelector) -> Self {
        self.skills = selector;
        self
    }

    /// Adds one directory searched for skills in addition to the harness policy.
    #[must_use]
    pub fn skill_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.skill_roots.push(root.into());
        self
    }

    /// Overrides the harness default for platform and CLI discovery.
    #[must_use]
    pub const fn environment_discovery(mut self, enabled: bool) -> Self {
        self.environment_discovery = Some(enabled);
        self
    }
}

/// Builds one reusable, workspace-independent [`Harness`].
pub struct HarnessBuilder {
    world_provider: Option<Box<dyn WorldProvider>>,
    duplicate_world: bool,
    providers: Vec<Box<dyn CapabilityProvider>>,
    profiles: Vec<ModelProfile>,
    default_profile: Option<String>,
    environment_discovery: bool,
    skill_policy: SkillDiscoveryPolicy,
    prompt_transform: PromptTransform,
}

impl HarnessBuilder {
    fn new() -> Self {
        Self {
            world_provider: None,
            duplicate_world: false,
            providers: Vec::new(),
            profiles: Vec::new(),
            default_profile: None,
            environment_discovery: true,
            skill_policy: SkillDiscoveryPolicy::default(),
            prompt_transform: PromptTransform::None,
        }
    }

    /// Adds the provider of one authoritative semantic world.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::Harness;
    /// use ansi::world::filesystem::FilesystemProvider;
    ///
    /// let builder = Harness::builder().world(FilesystemProvider);
    /// # let _ = builder;
    /// ```
    #[must_use]
    pub fn world(mut self, provider: impl WorldProvider + 'static) -> Self {
        if self.world_provider.is_some() {
            self.duplicate_world = true;
        }
        self.world_provider = Some(Box::new(provider));
        self
    }

    /// Adds a provider of one or more directly executed capabilities.
    #[must_use]
    pub fn provider(mut self, provider: impl CapabilityProvider + 'static) -> Self {
        self.providers.push(Box::new(provider));
        self
    }

    /// Adds one independently executable capability.
    #[must_use]
    pub fn capability(mut self, capability: impl Capability + 'static) -> Self {
        let contract = capability.contract();
        self.providers.push(Box::new(SingleCapabilityProvider {
            capability: Arc::new(capability),
            contract,
        }));
        self
    }

    /// Registers one authored profile.
    #[must_use]
    pub fn profile(mut self, profile: ModelProfile) -> Self {
        self.profiles.push(profile);
        self
    }

    /// Registers a profile and makes it the default for sessions that select none.
    #[must_use]
    pub fn default_profile(mut self, profile: ModelProfile) -> Self {
        self.default_profile = Some(profile.identity().as_str().to_owned());
        self.profiles.push(profile);
        self
    }

    /// Enables or disables platform and catalogued CLI discovery for sessions.
    #[must_use]
    pub const fn environment_discovery(mut self, enabled: bool) -> Self {
        self.environment_discovery = enabled;
        self
    }

    /// Selects independently configurable skill discovery behavior.
    #[must_use]
    pub fn skill_discovery(mut self, policy: SkillDiscoveryPolicy) -> Self {
        self.skill_policy = policy;
        self
    }

    /// Selects the default deterministic context policy for created agents.
    #[must_use]
    pub const fn prompt_transform(mut self, transform: PromptTransform) -> Self {
        self.prompt_transform = transform;
        self
    }

    /// Validates all tool contracts, profiles, and default semantics.
    pub fn build(self) -> Result<Harness, HarnessError> {
        match self.prompt_transform {
            PromptTransform::StructuralTrim {
                max_content_chars: 0,
            } => {
                return Err(HarnessError::InvalidPromptTransform {
                    policy: "structural-trim",
                });
            }
            PromptTransform::DropOldest { max_tokens: 0 } => {
                return Err(HarnessError::InvalidPromptTransform {
                    policy: "drop-oldest",
                });
            }
            PromptTransform::None
            | PromptTransform::StructuralTrim { .. }
            | PromptTransform::DropOldest { .. } => {}
        }
        if self.duplicate_world {
            return Err(HarnessError::MultipleWorlds);
        }

        let mut registered_tools = BTreeSet::new();
        if let Some(provider) = &self.world_provider {
            for contract in provider.contracts() {
                register_contract(&contract, &mut registered_tools)?;
            }
        }

        let mut providers = Vec::with_capacity(self.providers.len());
        for provider in self.providers {
            let mut owned = Vec::new();
            for contract in provider.contracts() {
                register_contract(&contract, &mut registered_tools)?;
                owned.push(contract.id().clone());
            }
            providers.push(ProviderRegistration {
                provider,
                tools: owned,
            });
        }

        let mut profiles = BTreeMap::new();
        for profile in self.profiles {
            let identity = profile.identity().as_str().to_owned();
            if identity.trim().is_empty() {
                return Err(HarnessError::EmptyProfileIdentity);
            }
            if profile.base_system_prompt().trim().is_empty() {
                return Err(HarnessError::EmptySystemPrompt { identity });
            }
            if profile.bindings().is_empty() {
                return Err(HarnessError::EmptyProfile { identity });
            }
            let surface =
                ModelSurface::compile(profile.bindings(), &registered_tools).map_err(|source| {
                    HarnessError::Profile {
                        identity: identity.clone(),
                        source,
                    }
                })?;
            if profiles
                .insert(identity.clone(), CompiledProfile { profile, surface })
                .is_some()
            {
                return Err(HarnessError::DuplicateProfile { identity });
            }
        }
        if profiles.is_empty() {
            return Err(HarnessError::NoProfiles);
        }
        let available = profiles.keys().cloned().collect::<Vec<_>>();
        let default_profile = self.default_profile.or_else(|| {
            (profiles.len() == 1).then(|| profiles.keys().next().expect("one profile").clone())
        });
        if let Some(default) = &default_profile
            && !profiles.contains_key(default)
        {
            return Err(HarnessError::UnknownProfile {
                identity: default.clone(),
                available,
            });
        }

        Ok(Harness {
            world_provider: self.world_provider,
            providers,
            profiles,
            default_profile,
            environment_discovery: self.environment_discovery,
            skill_policy: self.skill_policy,
            prompt_transform: self.prompt_transform,
        })
    }
}

/// Adds the packaged web tools to a profile when the HTTP stack is compiled in.
fn packaged_profile(profile: ModelProfile) -> ModelProfile {
    #[cfg(feature = "http")]
    {
        profile
            .bind(crate::surface::profile::web::search())
            .bind(crate::surface::profile::web::fetch())
    }
    #[cfg(not(feature = "http"))]
    {
        profile
    }
}

fn register_contract(
    contract: &ToolContract,
    registered: &mut BTreeSet<ToolId>,
) -> Result<(), HarnessError> {
    if contract.id().as_str().trim().is_empty() {
        return Err(HarnessError::EmptyToolId);
    }
    if !contract.canonical_parameters().is_object() {
        return Err(HarnessError::InvalidToolContract {
            tool: contract.id().clone(),
        });
    }
    if !registered.insert(contract.id().clone()) {
        return Err(HarnessError::DuplicateToolContract {
            tool: contract.id().clone(),
        });
    }
    Ok(())
}

struct CompiledProfile {
    profile: ModelProfile,
    surface: ModelSurface,
}

struct ProviderRegistration {
    provider: Box<dyn CapabilityProvider>,
    tools: Vec<ToolId>,
}

/// A validated, reusable runtime composed from static providers and profiles.
pub struct Harness {
    world_provider: Option<Box<dyn WorldProvider>>,
    providers: Vec<ProviderRegistration>,
    profiles: BTreeMap<String, CompiledProfile>,
    default_profile: Option<String>,
    environment_discovery: bool,
    skill_policy: SkillDiscoveryPolicy,
    prompt_transform: PromptTransform,
}

impl Harness {
    /// Starts a workspace-independent harness builder.
    #[must_use]
    pub fn builder() -> HarnessBuilder {
        HarnessBuilder::new()
    }

    /// Builds the packaged Pi-default runtime used by the repository binary.
    pub fn builtin() -> Result<Self, HarnessError> {
        HarnessBuilder::builtin().build()
    }
}

impl HarnessBuilder {
    /// Starts from the packaged runtime so callers can adjust it before building.
    #[must_use]
    pub fn builtin() -> Self {
        let builder = Harness::builder().world(FilesystemProvider);
        #[cfg(feature = "http")]
        let builder = builder.provider(ParallelProvider::from_environment());
        builder
            .default_profile(packaged_profile(ModelProfile::pi()))
            .profile(packaged_profile(ModelProfile::claude_code()))
            .profile(packaged_profile(ModelProfile::shell_command()))
    }
}

impl Harness {
    /// Returns the compiled profile identities in stable order.
    pub fn profile_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.profiles.keys().map(String::as_str)
    }

    /// Returns the profile used by sessions that select none, if configured.
    #[must_use]
    pub fn default_profile(&self) -> Option<&str> {
        self.default_profile.as_deref()
    }

    #[cfg(feature = "terminal")]
    pub(crate) fn profile_selectors(&self) -> impl Iterator<Item = &str> {
        self.profiles.keys().map(String::as_str)
    }

    /// Creates a workspace-bound session from the harness defaults and `options`.
    ///
    /// # Errors
    ///
    /// Returns an error when the profile is unknown, the world or a provider
    /// cannot start in `root`, or skill discovery fails.
    pub fn session(
        &self,
        root: impl AsRef<Path>,
        options: SessionOptions,
    ) -> Result<HarnessSession, HarnessError> {
        let SessionOptions {
            profile,
            skills,
            skill_roots,
            environment_discovery,
        } = options;
        let environment_discovery = environment_discovery.unwrap_or(self.environment_discovery);
        let (tools, world, profile, surface) =
            self.start_session(root, profile.as_deref(), environment_discovery)?;
        let mut policy = self.skill_policy.clone();
        for root in skill_roots {
            policy = policy.with_root(root);
        }
        let catalog =
            discover_skills(tools.root(), &policy, &skills).map_err(HarnessError::Skill)?;
        if !catalog.effective.is_empty() {
            for definition in surface.definitions() {
                if definition.name() == "activate_skill"
                    || definition.name() == "read_skill_resource"
                {
                    return Err(HarnessError::SkillToolCollision {
                        name: definition.name().to_owned(),
                    });
                }
            }
        }
        Ok(HarnessSession {
            environment: SessionEnvironment {
                router: tools,
                world,
            },
            profile,
            surface,
            catalog,
            prompt_transform: self.prompt_transform,
        })
    }

    pub(crate) fn start_session(
        &self,
        root: impl AsRef<Path>,
        requested: Option<&str>,
        environment_discovery: bool,
    ) -> Result<(CapabilityRouter, Box<dyn World>, ModelProfile, ModelSurface), HarnessError> {
        let identity = self.resolve_profile(requested)?;
        let compiled = self.profiles.get(identity).expect("resolved profile");
        let context = SessionContext::new_with_environment_discovery(root, environment_discovery)
            .map_err(HarnessError::SessionSetup)?;
        let world = match &self.world_provider {
            Some(provider) => provider
                .start(&context)
                .map_err(HarnessError::SessionSetup)?,
            None => Box::new(EmptyWorld),
        };
        let mut executors = Vec::with_capacity(self.providers.len());
        let mut routes = BTreeMap::new();
        for ProviderRegistration { provider, tools } in &self.providers {
            let provider_index = executors.len();
            executors.push(
                provider
                    .start(&context)
                    .map_err(HarnessError::SessionSetup)?,
            );
            for tool in tools {
                routes.insert(tool.clone(), provider_index);
            }
        }
        let mut surface = compiled.surface.clone();
        if let Some(environment) = context.execution_environment() {
            surface.append_description_for_target(
                &ToolId::new(crate::world::contracts::PROCESS_BASH),
                &environment.bash_description_context(context.workspace_root()),
            );
        }
        Ok((
            CapabilityRouter {
                context,
                executors,
                routes,
            },
            world,
            compiled.profile.clone(),
            surface,
        ))
    }

    fn resolve_profile<'a>(&'a self, requested: Option<&'a str>) -> Result<&'a str, HarnessError> {
        let requested =
            match requested {
                Some(requested) => requested,
                None => self.default_profile.as_deref().ok_or_else(|| {
                    HarnessError::ProfileRequired {
                        available: self.profiles.keys().cloned().collect(),
                    }
                })?,
            };
        if !self.profiles.contains_key(requested) {
            return Err(HarnessError::UnknownProfile {
                identity: requested.to_owned(),
                available: self.profiles.keys().cloned().collect(),
            });
        }
        Ok(requested)
    }
}

/// A validated workspace-bound session ready to attach to a conversation model.
pub struct HarnessSession {
    environment: SessionEnvironment,
    profile: ModelProfile,
    surface: ModelSurface,
    catalog: SkillCatalogSnapshot,
    prompt_transform: PromptTransform,
}

impl HarnessSession {
    /// Returns the exact discovered and selected skill catalog.
    #[must_use]
    pub const fn skill_catalog(&self) -> &SkillCatalogSnapshot {
        &self.catalog
    }

    /// Creates a coding agent using this session's executor, profile, and workspace.
    pub fn into_agent<M>(
        self,
        model: M,
        task: impl Into<String>,
    ) -> Result<CodingAgent<M>, ConversationError>
    where
        M: ConversationModel,
    {
        let root = self.environment.router.root().to_path_buf();
        let agent = CodingAgent::from_session(
            model,
            Box::new(self.environment),
            task,
            self.profile,
            self.surface,
            self.catalog,
            &root,
        )?;
        Ok(agent.with_prompt_transform(self.prompt_transform))
    }

    /// Creates an agent that is waiting for its first interactive user turn.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ansi::Harness;
    /// # use ansi::provider::model::openai::OpenAiChatCompletionsModel;
    /// # fn example(model: OpenAiChatCompletionsModel) -> Result<(), Box<dyn std::error::Error>> {
    /// let harness = Harness::builtin()?;
    /// let session = harness.session(".", ansi::SessionOptions::new())?;
    /// let agent = session.into_interactive_agent(model);
    /// assert!(agent.conversation().messages().is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub fn into_interactive_agent<M>(self, model: M) -> CodingAgent<M>
    where
        M: ConversationModel,
    {
        let root = self.environment.router.root().to_path_buf();
        CodingAgent::from_interactive_session(
            model,
            Box::new(self.environment),
            self.profile,
            self.surface,
            self.catalog,
            &root,
        )
        .with_prompt_transform(self.prompt_transform)
    }

    /// Returns the selected authored profile.
    #[must_use]
    pub const fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    /// Returns the canonical workspace root.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        self.environment.router.root()
    }

    /// Returns platform and CLI capabilities discovered for this session.
    #[must_use]
    pub fn execution_environment(&self) -> Option<&crate::environment::ExecutionEnvironment> {
        self.environment.router.context.execution_environment()
    }
}

/// Combines the workspace world and extension executors used by one agent session.
pub(crate) struct SessionEnvironment {
    router: CapabilityRouter,
    world: Box<dyn World>,
}

impl AgentEnvironment for SessionEnvironment {
    fn invalidate_world(&mut self) {
        self.world.invalidate();
    }

    fn observe_world(&mut self) -> Result<WorkspaceObserved, WorldError> {
        self.world.observe()
    }

    fn execute_action(
        &mut self,
        action: Action,
        cancellation: &CancellationToken,
    ) -> Result<WorldExecution, WorldError> {
        self.world.execute(action, cancellation)
    }

    fn action_retry_policy(&self, action: &Action) -> Option<crate::effect::RetryPolicy> {
        self.world.retry_policy(action)
    }

    fn execute_capability(&mut self, invocation: ToolInvocation) -> CapabilityOutcome {
        self.router.execute(invocation)
    }
}

/// Routes canonical invocations to workspace-bound provider executors.
pub(crate) struct CapabilityRouter {
    context: SessionContext,
    executors: Vec<Box<dyn CapabilityExecutor>>,
    routes: BTreeMap<ToolId, usize>,
}

impl CapabilityRouter {
    pub(crate) fn root(&self) -> &Path {
        self.context.workspace_root()
    }
}

impl CapabilityExecutor for CapabilityRouter {
    fn execute(&mut self, invocation: ToolInvocation) -> CapabilityOutcome {
        let Some(provider_index) = self.routes.get(invocation.tool_id()).copied() else {
            return CapabilityOutcome::error(
                CapabilityErrorCode::UnknownCapability,
                format!(
                    "no provider owns internal capability {}",
                    invocation.tool_id().as_str()
                ),
            );
        };
        self.executors[provider_index].execute(invocation)
    }
}

#[derive(Default)]
struct EmptyWorld;

impl World for EmptyWorld {
    fn observe(&mut self) -> Result<WorkspaceObserved, WorldError> {
        Ok(WorkspaceObserved {
            files: Vec::new(),
            workspace_revision: WorkspaceRevision::new("empty"),
        })
    }

    fn execute(
        &mut self,
        action: Action,
        _cancellation: &CancellationToken,
    ) -> Result<WorldExecution, WorldError> {
        Ok(WorldExecution {
            primary: Observation::ActionRejected(ActionRejected {
                action,
                reason: RejectionReason::Unsupported,
                message: "this ansi runtime has no semantic world".to_owned(),
                current_revision: None,
            }),
            refresh: WorkspaceRefresh::NotRequired,
        })
    }
}
